//! Baking annotations and interactive form fields permanently into page contents
//! (ISO 32000-2, 12.5.5).

use std::collections::HashSet;
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_core::number::format_real_f32;
use rupdf_core::{CancelToken, Matrix, Rect};
use rupdf_display::Usage;

use super::ProtectError;
use super::fields::form;
use super::read;
use crate::content::{AppearanceBuilder, AppearanceRequest};
use crate::interactive::InteractiveAppearances;
use crate::syntax::{Dict, Edit, File, Name, Object, Stream};

const FLATE_LEVEL: u8 = 6;

const FLAG_HIDDEN: i64 = 1 << 1;
const FLAG_PRINT: i64 = 1 << 2;
const FLAG_NO_ZOOM: i64 = 1 << 3;
const FLAG_NO_ROTATE: i64 = 1 << 4;
const FLAG_NO_VIEW: i64 = 1 << 5;

/// Which annotations and form fields [`bake`] flattens into page contents.
#[derive(Clone)]
#[non_exhaustive]
pub struct BakeOptions {
    /// Bake non-widget annotations into page contents.
    pub annotations: bool,
    /// Bake interactive form field widgets into page contents and remove them from `/AcroForm`.
    pub forms: bool,
    /// Usage context determining visibility (`View`, `Print`, `Export`).
    pub usage: Usage,
    /// Pages to bake (zero-based), or `None` for every page.
    pub pages: Option<Vec<usize>>,
    /// Optional builder for annotations that lack an `/AP /N` appearance stream.
    pub appearance_builder: Option<Arc<dyn AppearanceBuilder>>,
}

impl Default for BakeOptions {
    fn default() -> Self {
        Self {
            annotations: true,
            forms: true,
            usage: Usage::View,
            pages: None,
            appearance_builder: None,
        }
    }
}

impl std::fmt::Debug for BakeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BakeOptions")
            .field("annotations", &self.annotations)
            .field("forms", &self.forms)
            .field("usage", &self.usage)
            .field("pages", &self.pages)
            .field("has_appearance_builder", &self.appearance_builder.is_some())
            .finish()
    }
}

/// Summary of what [`bake`] flattened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct BakeReport {
    /// Non-widget annotations baked into page contents.
    pub baked_annotations: usize,
    /// Form widget annotations baked into page contents.
    pub baked_widgets: usize,
}

/// Flattens annotations and/or form fields into page contents and returns a new [`File`].
///
/// Existing page content is wrapped in `q ... Q` before drawing baked appearances so unbalanced
/// graphics state in the page cannot distort flattened appearances.
///
/// # Errors
///
/// Fails if any page index is out of range, a page is inline inside the page tree, or `cancel`
/// is cancelled.
pub fn bake(
    file: &File,
    options: &BakeOptions,
    cancel: &CancelToken,
) -> Result<(File, BakeReport), ProtectError> {
    cancel.check()?;
    if !options.annotations && !options.forms {
        return Ok((file.clone(), BakeReport::default()));
    }
    let pages = read::page_list(file, options.pages.as_deref())?;
    let mut edit = Edit::new(file);
    let mut report = BakeReport::default();
    let mut baked_widget_ids: HashSet<u32> = HashSet::new();
    let mut fallback_builder: Option<InteractiveAppearances> = None;

    for page_index in pages {
        cancel.check()?;
        let snapshot = edit.file().clone();
        let page = snapshot.page(page_index)?;
        let Some(page_id) = page.id() else {
            return Err(ProtectError::Unsupported(
                "baking a page stored inline in the page tree",
            ));
        };
        let annots = read::array(&snapshot, page.dict(), "Annots");
        if annots.is_empty() {
            continue;
        }

        let geometry = page.geometry(&snapshot);
        let rotation = geometry.rotation();
        let user_unit = geometry.user_unit();
        let mut resources = Dict::clone(&read::page_resources(&snapshot, &page));
        let mut xobjects = read::dict(&snapshot, &resources, "XObject");
        let mut ext_gstates = read::dict(&snapshot, &resources, "ExtGState");
        let mut properties = read::dict(&snapshot, &resources, "Properties");
        let mut kept_annots: Vec<Object> = Vec::with_capacity(annots.len());
        let mut pending_popups: Vec<(Option<u32>, Object)> = Vec::new();
        let mut draw_ops = String::new();
        let mut counter = 0_usize;
        let mut baked_parent_ids: HashSet<u32> = HashSet::new();
        let mut changed_page = false;

        for item in annots {
            let resolved = snapshot.resolve(&item);
            let Some(dict) = resolved.as_dict() else {
                kept_annots.push(item);
                continue;
            };
            let subtype = read::name(&snapshot, dict, "Subtype").unwrap_or_default();

            // Never flatten or delete clickable links.
            if subtype == "Link" {
                kept_annots.push(item);
                continue;
            }
            // Defer popups until we know whether their parent annotation was actually baked.
            if subtype == "Popup" {
                let parent_id = dict
                    .get("Parent")
                    .and_then(Object::as_reference)
                    .map(|p| p.number);
                pending_popups.push((parent_id, item));
                continue;
            }

            let is_widget = subtype == "Widget";
            let should_bake = if is_widget {
                options.forms
            } else {
                options.annotations
            };
            if !should_bake {
                kept_annots.push(item);
                continue;
            }

            if !is_visible(&snapshot, dict, options.usage) {
                // Non-visual interactive/container annotations lacking `/AP` remain intact;
                // explicitly hidden visual annotations flatten to nothing.
                if is_non_visual_subtype(&subtype) && normal_appearance(&snapshot, dict).is_none() {
                    kept_annots.push(item);
                } else {
                    changed_page = true;
                    if is_widget {
                        report.baked_widgets += 1;
                        if let Some(id) = item.as_reference() {
                            baked_widget_ids.insert(id.number);
                        }
                    } else {
                        report.baked_annotations += 1;
                        if let Some(id) = item.as_reference() {
                            baked_parent_ids.insert(id.number);
                        }
                    }
                }
                continue;
            }

            let existing = normal_appearance(&snapshot, dict);
            let req = AppearanceRequest {
                file: &snapshot,
                page: &page,
                annotation: dict,
                id: item.as_reference(),
                existing: existing.as_ref().map(|(_, s)| s),
            };
            let built = match options.appearance_builder.as_deref() {
                Some(builder) => builder.build(&req),
                None => fallback_builder
                    .get_or_insert_with(InteractiveAppearances::default)
                    .build(&req),
            };

            let appearance_obj = match built {
                Some(stream) => Some((edit.add(Stream::clone(&stream)).into(), stream)),
                None => existing,
            };

            let (Some((form_ref, appearance)), Some(rect)) =
                (appearance_obj, read::rect(&snapshot, dict, "Rect"))
            else {
                // Keep annotations that lack an appearance and could not generate one (such as
                // non-visual multimedia/container annotations) rather than silently deleting them.
                kept_annots.push(item);
                continue;
            };
            let flags = read::int(&snapshot, dict, "F").unwrap_or(0);
            let Some(mut placement) = fit_appearance(
                &snapshot,
                &appearance,
                rect,
                flags & FLAG_NO_ZOOM != 0,
                user_unit,
            ) else {
                kept_annots.push(item);
                continue;
            };

            changed_page = true;
            if is_widget {
                report.baked_widgets += 1;
                if let Some(id) = item.as_reference() {
                    baked_widget_ids.insert(id.number);
                }
            } else {
                report.baked_annotations += 1;
                if let Some(id) = item.as_reference() {
                    baked_parent_ids.insert(id.number);
                }
            }

            if flags & FLAG_NO_ROTATE != 0 && rotation != 0 {
                placement = placement
                    .concat(Matrix::translate(-rect.x0, -rect.y1))
                    .concat(Matrix::rotate(rotation as f32))
                    .concat(Matrix::translate(rect.x0, rect.y1));
            }

            let xobj_name = fresh_name(&xobjects, "RuBake", &mut counter);
            xobjects.insert(xobj_name.clone(), form_ref);

            let oc_prop = dict.get("OC").cloned().map(|oc_obj| {
                let prop_name = fresh_name(&properties, "RuBakeOC", &mut counter);
                properties.insert(prop_name.clone(), oc_obj);
                prop_name
            });
            if let Some(prop_name) = &oc_prop {
                draw_ops.push_str(&format!("/OC /{} BDC\n", prop_name.to_text()));
            }
            draw_ops.push_str("q\n");
            if let Some(bm) = read::name(&snapshot, dict, "BM")
                && bm != "Normal"
            {
                let gs_name = fresh_name(&ext_gstates, "RuBakeGS", &mut counter);
                let mut gs = Dict::new();
                gs.set("Type", Object::name("ExtGState"));
                gs.set("BM", Object::name(bm));
                let gs_ref = edit.add(gs);
                ext_gstates.insert(gs_name.clone(), gs_ref.into());
                draw_ops.push_str(&format!("/{} gs\n", gs_name.to_text()));
            }
            let num = format_real_f32;
            draw_ops.push_str(&format!(
                "{} {} {} {} {} {} cm\n/{} Do\nQ\n",
                num(placement.a),
                num(placement.b),
                num(placement.c),
                num(placement.d),
                num(placement.e),
                num(placement.f),
                xobj_name.to_text()
            ));
            if oc_prop.is_some() {
                draw_ops.push_str("EMC\n");
            }
        }

        for (parent_id, popup_item) in pending_popups {
            let drop_popup = match parent_id {
                Some(pid) => baked_parent_ids.contains(&pid),
                None => options.annotations,
            };
            if drop_popup {
                changed_page = true;
            } else {
                kept_annots.push(popup_item);
            }
        }

        if !changed_page {
            continue;
        }

        if !draw_ops.is_empty() {
            let existing_content = read::page_content(&snapshot, &page)?;
            let mut combined = Vec::with_capacity(existing_content.len() + draw_ops.len() + 8);
            if !existing_content.is_empty() {
                combined.extend_from_slice(b"q\n");
                combined.extend_from_slice(&existing_content);
                combined.extend_from_slice(b"\nQ\n");
            }
            combined.extend_from_slice(draw_ops.as_bytes());
            let mut stream_dict = Dict::new();
            stream_dict.set("Filter", Object::name("FlateDecode"));
            let new_content = edit.add(Stream::new(
                stream_dict,
                encode_flate(&combined, FLATE_LEVEL),
            ));

            resources.set("XObject", xobjects);
            if !ext_gstates.is_empty() {
                resources.set("ExtGState", ext_gstates);
            }
            if !properties.is_empty() {
                resources.set("Properties", properties);
            }
            edit.update_dict(page_id, |dict| {
                dict.set("Contents", new_content);
                dict.set("Resources", resources);
            })?;
        }

        edit.update_dict(page_id, |dict| {
            if kept_annots.is_empty() {
                dict.remove("Annots");
            } else {
                dict.set("Annots", kept_annots);
            }
        })?;
    }

    // Prune baked widgets from /AcroForm /Fields (and remove /AcroForm if completely baked).
    if options.forms && !baked_widget_ids.is_empty() {
        prune_acroform(&mut edit, &baked_widget_ids);
    }

    Ok((edit.commit(), report))
}

fn is_non_visual_subtype(subtype: &str) -> bool {
    matches!(
        subtype,
        "Link" | "Popup" | "Movie" | "Screen" | "3D" | "RichMedia" | "TrapNet"
    )
}

fn is_visible(file: &File, annot: &Dict, usage: Usage) -> bool {
    let flags = read::int(file, annot, "F").unwrap_or(0);
    if flags & FLAG_HIDDEN != 0 {
        return false;
    }
    match usage {
        Usage::Print => flags & FLAG_PRINT != 0,
        Usage::View | Usage::Export => flags & FLAG_NO_VIEW == 0,
    }
}

fn normal_appearance(file: &File, annot: &Dict) -> Option<(Object, Arc<Stream>)> {
    let ap = file.get(annot, "AP");
    let ap_dict = ap.as_dict()?;
    let n_raw = ap_dict.get("N")?;
    match file.resolve(n_raw) {
        Object::Stream(stream) => Some((n_raw.clone(), stream)),
        Object::Dict(states) => {
            let state = read::name(file, annot, "AS")?;
            let state_raw = states.get_bytes(state.as_bytes())?;
            match file.resolve(state_raw) {
                Object::Stream(stream) => Some((state_raw.clone(), stream)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn fit_appearance(
    file: &File,
    appearance: &Stream,
    rect: Rect,
    no_zoom: bool,
    user_unit: f32,
) -> Option<Matrix> {
    let bbox = read::rect(file, &appearance.dict, "BBox")?;
    let matrix = read::matrix(file, &appearance.dict, "Matrix");
    let shown = matrix.transform_rect(bbox);
    let fitted = if no_zoom {
        let s = if user_unit > 0.0 && (user_unit - 1.0).abs() > 1e-6 {
            1.0 / user_unit
        } else {
            1.0
        };
        Matrix::translate(-shown.x0, -shown.y1)
            .concat(Matrix::scale(s, s))
            .concat(Matrix::translate(rect.x0, rect.y1))
    } else {
        let scale = |wanted: f32, own: f32| if own > 0.0 { wanted / own } else { 1.0 };
        let (sx, sy) = (
            scale(rect.width(), shown.width()),
            scale(rect.height(), shown.height()),
        );
        Matrix::translate(-shown.x0, -shown.y0)
            .concat(Matrix::scale(sx, sy))
            .concat(Matrix::translate(rect.x0, rect.y0))
    };
    fitted.is_finite().then_some(fitted)
}

fn fresh_name(dict: &Dict, prefix: &str, counter: &mut usize) -> Name {
    loop {
        *counter += 1;
        let candidate = Name::new(format!("{prefix}{}", *counter));
        if dict.get_bytes(candidate.as_bytes()).is_none() {
            return candidate;
        }
    }
}

fn prune_acroform(edit: &mut Edit, baked_widgets: &HashSet<u32>) {
    let file = edit.file().clone();
    let mut acro = form(&file);
    if acro.is_empty() {
        return;
    }
    let fields = read::array(&file, &acro, "Fields");
    let mut kept = Vec::new();
    for field_obj in fields {
        if let Some(id) = field_obj.as_reference()
            && baked_widgets.contains(&id.number)
        {
            continue;
        }
        if let Some(id) = field_obj.as_reference()
            && let Object::Dict(dict) = file.object(id)
            && dict.contains_key("Kids")
        {
            let kids = read::array(&file, &dict, "Kids");
            let kept_kids: Vec<Object> = kids
                .into_iter()
                .filter(|k| {
                    k.as_reference()
                        .is_none_or(|kid_id| !baked_widgets.contains(&kid_id.number))
                })
                .collect();
            if kept_kids.is_empty() {
                continue;
            }
            let _ = edit.update_dict(id, |d| d.set("Kids", kept_kids));
        }
        kept.push(field_obj);
    }
    if kept.is_empty() {
        edit.update_root(|root| {
            root.remove("AcroForm");
        });
    } else {
        acro.set("Fields", kept);
        edit.update_root(|root| root.set("AcroForm", acro));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::{page_file_with, page_text, stream};

    #[test]
    fn bakes_annotations_and_forms_separately_and_together() {
        let ap = stream(
            "/Type/XObject/Subtype/Form/BBox[0 0 20 10]",
            "0 0 20 10 re f",
        );
        let objects = format!(
            "5 0 obj{ap}endobj \
             6 0 obj<</Type/Annot/Subtype/Square/Rect[10 20 50 40]/AP<</N 5 0 R>>>>endobj \
             7 0 obj<</Type/Annot/Subtype/Widget/FT/Tx/T(name)/V(Ada)/Rect[10 60 90 80]/AP<</N 5 0 R>>>>endobj"
        );
        let file = page_file_with(
            "/AcroForm<</Fields[7 0 R]>>",
            "/Annots[6 0 R 7 0 R]",
            "BT ET",
            &objects,
        );

        // Bake only annotations (keep forms).
        let (annot_only, rep1) = bake(
            &file,
            &BakeOptions {
                annotations: true,
                forms: false,
                ..BakeOptions::default()
            },
            &CancelToken::default(),
        )
        .expect("bakes annotations");
        assert_eq!(rep1.baked_annotations, 1);
        assert_eq!(rep1.baked_widgets, 0);
        let p0 = annot_only.page(0).expect("page");
        assert_eq!(read::array(&annot_only, p0.dict(), "Annots").len(), 1);
        assert!(page_text(&annot_only, 0).contains("Do"));

        // Bake both annotations and forms.
        let (all, rep2) =
            bake(&file, &BakeOptions::default(), &CancelToken::default()).expect("bakes all");
        assert_eq!((rep2.baked_annotations, rep2.baked_widgets), (1, 1));
        assert!(read::array(&all, all.page(0).expect("p").dict(), "Annots").is_empty());
        assert!(!all.root().contains_key("AcroForm"));
    }

    #[test]
    fn bake_preserves_links_generates_missing_appearances_and_keeps_non_visual_annots() {
        // Object 5: /Link annotation (must be preserved).
        // Object 6: /Square annotation WITHOUT /AP (appearance must be generated and baked!).
        // Object 7: /Movie annotation WITHOUT /AP (non-visual, cannot generate AP -> must be kept!).
        let objects = "\
            5 0 obj<</Type/Annot/Subtype/Link/Rect[10 10 60 25]/A<</S/URI/URI(https://example.com)>>>>endobj \
            6 0 obj<</Type/Annot/Subtype/Square/Rect[10 30 60 55]/C[1 0 0]/BS<</W 2>>>>endobj \
            7 0 obj<</Type/Annot/Subtype/Movie/Rect[10 60 60 85]/T(Clip)>>endobj";
        let file = page_file_with("", "/Annots[5 0 R 6 0 R 7 0 R]", "BT ET", objects);

        let (baked, report) =
            bake(&file, &BakeOptions::default(), &CancelToken::default()).expect("bakes");
        assert_eq!(report.baked_annotations, 1);
        assert!(
            page_text(&baked, 0).contains("Do"),
            "generated Square appearance should be drawn into page content"
        );

        let kept = read::array(&baked, baked.page(0).expect("page").dict(), "Annots");
        let kept_subtypes: Vec<String> = kept
            .iter()
            .filter_map(|o| baked.resolve(o).as_dict().cloned())
            .filter_map(|d| read::name(&baked, &d, "Subtype"))
            .collect();
        assert_eq!(kept_subtypes, vec!["Link".to_owned(), "Movie".to_owned()]);
    }
}
