//! Interactive PDF forms: reading, editing, validating, exporting, importing, XFA inspection, and
//! widget appearance generation (ISO 32000-2, clause 12.7).

mod appearance;
mod edit;
mod model;

pub use appearance::InteractiveAppearances;
pub(in crate::interactive) use appearance::{draw_widget, draw_widget_with_display, inner_box};
pub(in crate::interactive) use edit::detach_widget;
pub use edit::{
    ButtonIconSlot, ExportFilter, FieldEdit, FormEdit, HttpMethod, NeedAppearances, ResetScope,
    SubmitFlags, SubmitFormat, SubmitOptions, SubmittedData, WritePolicy, export_values,
    parse_url_encoded_values, parse_xfdf_values, submit_data,
};
pub(in crate::interactive) use model::form_resources;
pub use model::{
    AppearanceCharacteristics, CaptionLayout, ChoiceOption, Field, FieldKind, FieldValue, Form,
    IconFit, IconScaleType, IconScaleWhen, SignatureFlags, Widget, XfaPacket,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use rupdf_core::Rect;
    use rupdf_display::{PageOptions, PagedDocument};

    use super::*;
    use crate::PdfDocument;
    use crate::interactive::annotation_edit::delete_annotation;
    use crate::interactive::appearance::StampContent;
    use crate::interactive::rich::{RichStyle, RichText};
    use crate::interactive::style::{
        Border, BorderStyle, Color, DefaultAppearance, FieldFlags, TextAlign,
    };
    use crate::interactive::testing::{appearances, content_of, one_page};
    use crate::resource::LoaderOptions;
    use crate::syntax::{Dict, Edit, File, Object, OpenOptions, Stream};

    #[test]
    fn field_tree_inherits_attributes_and_breaks_cycles() {
        let raw = b"%PDF-1.7\n\
1 0 obj << /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] /DA (/Helv 11 Tf 0 g) /Q 2 /NeedAppearances true >> >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /Annots [5 0 R 6 0 R] >> endobj\n\
4 0 obj << /T (person) /FT /Tx /Ff 4096 /MaxLen 20 /Kids [5 0 R 6 0 R 4 0 R] >> endobj\n\
5 0 obj << /T (first) /Parent 4 0 R /Subtype /Widget /Rect [10 10 100 30] /V (Ada) >> endobj\n\
6 0 obj << /T (last) /Parent 4 0 R /Subtype /Widget /Rect [10 40 100 60] /V (Lovelace) /Q 1 >> endobj\n\
startxref\n0\n%%EOF\n";
        let file = File::open(Arc::from(&raw[..]), &OpenOptions::default()).expect("opens");
        let form = Form::new(&file);
        assert!(form.has_form());
        assert!(form.need_appearances());
        let fields = form.fields();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].full_name(), "person.first");
        assert_eq!(fields[0].kind(), Some(FieldKind::Text));
        assert!(fields[0].is_multiline());
        assert_eq!(fields[0].max_len(), Some(20));
        assert_eq!(fields[0].align(), TextAlign::Right);
        assert_eq!(fields[0].default_appearance().size, 11.0);
        assert_eq!(fields[0].value(), FieldValue::Text("Ada".into()));
        assert_eq!(fields[1].full_name(), "person.last");
        assert_eq!(fields[1].align(), TextAlign::Center);
    }

    #[test]
    fn creates_validates_renames_groups_and_deletes_all_field_types() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let rect = |y: f32| Rect::new(10.0, y, 110.0, y + 20.0);

        let btn = FormEdit::new(&mut edit)
            .create_field(0, "submit", FieldKind::PushButton, rect(10.0), &mut looks)
            .expect("push button");
        let chk = FormEdit::new(&mut edit)
            .create_field(0, "agree", FieldKind::CheckBox, rect(40.0), &mut looks)
            .expect("checkbox");
        let radio = FormEdit::new(&mut edit)
            .create_field(0, "color", FieldKind::RadioGroup, rect(70.0), &mut looks)
            .expect("radio");
        let radio2 = FormEdit::new(&mut edit)
            .add_widget(
                radio,
                0,
                Rect::new(120.0, 70.0, 140.0, 90.0),
                Some("Blue"),
                &mut looks,
            )
            .expect("second radio");
        let text = FormEdit::new(&mut edit)
            .create_field(0, "user.code", FieldKind::Text, rect(100.0), &mut looks)
            .expect("text");
        let combo = FormEdit::new(&mut edit)
            .create_field(0, "country", FieldKind::ComboBox, rect(130.0), &mut looks)
            .expect("combo");
        let list = FormEdit::new(&mut edit)
            .create_field(
                0,
                "tags",
                FieldKind::ListBox,
                Rect::new(10.0, 160.0, 110.0, 220.0),
                &mut looks,
            )
            .expect("list");
        let sig = FormEdit::new(&mut edit)
            .create_field(0, "sig", FieldKind::Signature, rect(230.0), &mut looks)
            .expect("sig");

        // Configure push button MK caption + icon + rotation.
        let mut btn_edit = FieldEdit::new(&mut edit, btn).expect("btn");
        let mk = AppearanceCharacteristics {
            rotation: 90,
            normal_caption: Some("Send".into()),
            background_color: Some(Color::Rgb([0.85, 0.9, 1.0])),
            border_color: Some(Color::BLACK),
            caption_layout: CaptionLayout::CaptionRightOfIcon,
            ..AppearanceCharacteristics::default()
        };
        let img = StampContent::Image(b"P5 2 2 255\n\x00\xff\xff\x00".to_vec());
        btn_edit
            .set_characteristics(&mk)
            .set_icon(ButtonIconSlot::Normal, &img, &mut looks)
            .expect("icon");
        btn_edit.finish(&mut looks).expect("btn finish");

        // Configure comb text field with MaxLen 4.
        let mut txt_edit = FieldEdit::new(&mut edit, text).expect("txt");
        txt_edit
            .set_flags(FieldFlags::COMB)
            .set_max_len(Some(4))
            .set_align(TextAlign::Center)
            .set_default_value(&FieldValue::Text("0000".into()));
        txt_edit.finish(&mut looks).expect("txt finish");

        // Validation enforces MaxLen.
        assert!(
            FormEdit::new(&mut edit)
                .set_value(
                    text,
                    &FieldValue::Text("12345".into()),
                    WritePolicy::EnforceReadOnly,
                    &mut looks,
                )
                .is_err()
        );
        FormEdit::new(&mut edit)
            .set_value(
                text,
                &FieldValue::Text("42".into()),
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )
            .expect("valid comb text");
        assert!(content_of(&edit, text).contains("/Tx BMC"));

        // Checkbox toggle.
        let state = FormEdit::new(&mut edit)
            .toggle_button(chk, WritePolicy::EnforceReadOnly, &mut looks)
            .expect("toggle chk");
        assert_eq!(state, FieldValue::Button("Yes".into()));

        // Radio toggle selects second widget.
        let state = FormEdit::new(&mut edit)
            .toggle_button(radio2, WritePolicy::EnforceReadOnly, &mut looks)
            .expect("toggle radio");
        assert_eq!(state, FieldValue::Button("Blue".into()));

        // Combo options & validation.
        let mut combo_edit = FieldEdit::new(&mut edit, combo).expect("combo");
        combo_edit.set_options(&[
            ChoiceOption::with_export("US", "United States"),
            ChoiceOption::with_export("DE", "Germany"),
        ]);
        combo_edit.finish(&mut looks).expect("combo finish");
        assert!(
            FormEdit::new(&mut edit)
                .set_value(
                    combo,
                    &FieldValue::Text("Unknown".into()),
                    WritePolicy::EnforceReadOnly,
                    &mut looks,
                )
                .is_err()
        );
        FormEdit::new(&mut edit)
            .set_value(
                combo,
                &FieldValue::Text("Germany".into()),
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )
            .expect("valid combo");

        // Multi-select list box.
        let mut list_edit = FieldEdit::new(&mut edit, list).expect("list");
        list_edit.set_flags(FieldFlags::MULTI_SELECT).set_options(&[
            ChoiceOption::new("Alpha"),
            ChoiceOption::new("Beta"),
            ChoiceOption::new("Gamma"),
        ]);
        list_edit.finish(&mut looks).expect("list finish");
        FormEdit::new(&mut edit)
            .set_selected_indices(list, &[0, 2], WritePolicy::EnforceReadOnly, &mut looks)
            .expect("multi select");

        // Signature placeholder refuses plain value.
        assert!(
            FormEdit::new(&mut edit)
                .set_value(
                    sig,
                    &FieldValue::Text("signed".into()),
                    WritePolicy::EnforceReadOnly,
                    &mut looks,
                )
                .is_err()
        );

        // Calculation order, rename, and grouping.
        FormEdit::new(&mut edit)
            .set_calculation_order(&[text])
            .expect("co");
        assert_eq!(Form::new(edit.file()).calculation_order(), [text]);

        FormEdit::new(&mut edit)
            .rename_field(text, "user.pin")
            .expect("rename");
        assert!(Form::new(edit.file()).find("user.pin").is_some());

        FormEdit::new(&mut edit)
            .group_fields("meta", &[combo])
            .expect("group");
        assert!(Form::new(edit.file()).find("meta.country").is_some());

        // Export, submit, XFDF round-trip, URL round-trip, reset.
        let file = edit.file().clone();
        let exported = export_values(&file, ExportFilter::Exportable);
        assert_eq!(
            exported.get("user.pin"),
            Some(&FieldValue::Text("42".into()))
        );
        assert_eq!(
            exported.get("tags"),
            Some(&FieldValue::Choices(vec!["Alpha".into(), "Gamma".into()]))
        );

        let xfdf = submit_data(
            &file,
            &SubmitOptions {
                format: SubmitFormat::Xfdf,
                target_url: Some("https://example.invalid/submit"),
                ..SubmitOptions::default()
            },
        )
        .expect("xfdf");
        let parsed = parse_xfdf_values(&xfdf.payload).expect("parses xfdf");
        assert_eq!(parsed.get("user.pin"), Some(&FieldValue::Text("42".into())));

        let url = submit_data(
            &file,
            &SubmitOptions {
                format: SubmitFormat::UrlEncoded,
                ..SubmitOptions::default()
            },
        )
        .expect("url");
        let parsed_url = parse_url_encoded_values(&url.payload);
        assert_eq!(
            parsed_url.get("meta.country"),
            Some(&FieldValue::Text("DE".into()))
        );

        // Reset restores default value.
        FormEdit::new(&mut edit)
            .reset(ResetScope::Include(&["user"]), &mut looks)
            .expect("reset");
        assert_eq!(
            Form::new(edit.file())
                .find("user.pin")
                .expect("pin")
                .value(),
            FieldValue::Text("0000".into())
        );

        // Import values back.
        let mut import_map = BTreeMap::new();
        import_map.insert("user.pin".to_owned(), FieldValue::Text("9876".into()));
        let imported = FormEdit::new(&mut edit)
            .import_values(&import_map, WritePolicy::EnforceReadOnly, &mut looks)
            .expect("import");
        assert_eq!(imported, ["user.pin"]);
        assert_eq!(
            Form::new(edit.file())
                .find("user.pin")
                .expect("pin")
                .value(),
            FieldValue::Text("9876".into())
        );

        // Rich text value on text field.
        let rich = RichText::from_plain("Hello", &RichStyle::default());
        let mut pin_edit = FieldEdit::new(&mut edit, text).expect("pin");
        pin_edit.set_flags(FieldFlags::RICH_TEXT).set_max_len(None);
        pin_edit.finish(&mut looks).expect("pin rich flag");
        FormEdit::new(&mut edit)
            .set_rich_value(text, &rich, WritePolicy::EnforceReadOnly, &mut looks)
            .expect("rich value");
        assert!(
            Form::new(edit.file())
                .find("user.pin")
                .expect("pin")
                .rich_text()
                .is_some()
        );

        // Deleting widget via delete_annotation detaches from field.
        delete_annotation(&mut edit, 0, chk).expect("delete checkbox widget");
        assert!(Form::new(edit.file()).find("agree").is_none());

        // Deleting whole field removes it cleanly.
        FormEdit::new(&mut edit)
            .delete_field(radio)
            .expect("delete radio");
        assert!(Form::new(edit.file()).find("color").is_none());

        looks.finish(&mut edit).expect("embed fonts");
    }

    #[test]
    fn xfa_detection_and_xml_reading() {
        let mut edit = Edit::new(&one_page());
        let s1 = edit.add(Stream::new(
            Dict::new(),
            b"<xdp:xdp><datasets><data><name>Ada</name></data></datasets></xdp:xdp>"[..].to_vec(),
        ));
        let mut acro = Dict::new();
        acro.set(
            "XFA",
            vec![
                Object::String("datasets".as_bytes().to_vec().into()),
                s1.into(),
            ],
        );
        let acro_id = edit.add(acro);
        edit.update_root(|root| root.set("AcroForm", acro_id));
        let file = edit.commit();
        let form = Form::new(&file);
        assert!(form.has_xfa());
        assert_eq!(form.xfa_packets().len(), 1);
        let xml = form.xfa_document().expect("xml doc");
        assert!(xml.document_node().text().contains("Ada"));
    }

    #[test]
    fn interactive_appearances_hook_draws_missing_widget_appearance() {
        let mut edit = Edit::new(&one_page());
        let page_id = edit.file().page(0).expect("page").id().expect("id");
        let mut widget = Dict::new();
        widget.set("Type", Object::name("Annot"));
        widget.set("Subtype", Object::name("Widget"));
        widget.set("FT", Object::name("Tx"));
        widget.set("T", Object::String("note".as_bytes().to_vec().into()));
        widget.set("V", Object::String("Hello".as_bytes().to_vec().into()));
        widget.set("DA", DefaultAppearance::default().write());
        widget.set(
            "Rect",
            vec![
                Object::Int(10),
                Object::Int(10),
                Object::Int(100),
                Object::Int(30),
            ],
        );
        widget.set("F", Object::Int(4));
        widget.set("P", page_id);
        let (bs, _) = Border {
            style: BorderStyle::Solid,
            ..Border::solid(1.0)
        }
        .write();
        widget.set("BS", bs);
        let wid = edit.add(widget);
        edit.update_dict(page_id, |p| p.set("Annots", vec![Object::from(wid)]))
            .expect("annots");
        let mut acro = Dict::new();
        acro.set("Fields", vec![Object::from(wid)]);
        acro.set("NeedAppearances", true);
        let acro_id = edit.add(acro);
        edit.update_root(|r| r.set("AcroForm", acro_id));
        let file = edit.commit();

        let options = LoaderOptions {
            fonts: Arc::new(rupdf_font::FontLibrary::new()),
            ..LoaderOptions::default()
        };
        let doc = PdfDocument::new(file, options.clone())
            .with_appearance_builder(Arc::new(InteractiveAppearances::new(options)));
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("display list");
        assert!(!list.is_empty());
    }

    #[test]
    fn comb_field_with_huge_max_len_caps_cells_without_oom() {
        // Comb flag is bit 25 (1 << 24 = 16_777_216).
        let raw = b"%PDF-1.7\n\
1 0 obj << /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] /NeedAppearances true >> >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 100] >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /Annots [4 0 R] >> endobj\n\
4 0 obj << /Type /Annot /Subtype /Widget /FT /Tx /Ff 16777216 /MaxLen 2147483647 /T (pin) /V (1234) /DA (/Helv 10 Tf 0 g) /MK << /BC [0 0 0] >> /BS << /W 1 /S /S >> /Rect [10 10 190 35] /F 4 >> endobj\n\
startxref\n0\n%%EOF\n";
        let file = File::open(Arc::from(&raw[..]), &OpenOptions::default()).expect("opens");
        let options = LoaderOptions {
            fonts: Arc::new(rupdf_font::FontLibrary::new()),
            ..LoaderOptions::default()
        };
        let doc = PdfDocument::new(file, options.clone())
            .with_appearance_builder(Arc::new(InteractiveAppearances::new(options)));
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("renders huge MaxLen comb widget within bounds");
        assert!(!list.is_empty());
    }
}
