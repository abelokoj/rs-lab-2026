//! Interactive PDF features (ISO 32000-2, clauses 12.5 to 12.7): annotations of every PDF 2.0
//! type, appearance stream generation, interactive forms, UI-less interaction, and sandboxed form
//! `JavaScript` through `rupdf-js`.
//!
//! - [`annotations`], [`Annotation`], [`AnnotationEdit`], [`delete_annotation`], [`make_editable`],
//!   and [`set_popup`] read, create, edit, and delete annotations of all 28 PDF 2.0 types.
//! - [`Appearances`] and [`InteractiveAppearances`] (implementing
//!   [`crate::content::AppearanceBuilder`]) generate compact appearance streams with subset fonts,
//!   shaping, and right-to-left layout.
//! - [`Form`], [`Field`], [`Widget`], [`FormEdit`], [`FieldEdit`], [`export_values`], and
//!   [`submit_data`] handle the full form field tree with inheritance, validation, calculation
//!   order, reset, export/import, and XFA XML reading.
//! - [`hit_test`], [`tab_order`], [`TextSession`], [`ChoiceSession`], and [`Interaction`] provide
//!   UI-less hit testing, focus/tab navigation, text editing, and choice selection.
//! - [`ScriptEngine`] and [`FormScriptHost`] run PDF form scripts (disabled by default) with
//!   Acrobat `Doc`, `Field`, `Event`, `Annot`, `app`, `util`, `color`, `console`, and `AF*`
//!   functions in exact Keystroke -> Validate -> Calculate -> Format order.
//!
//! Every change goes through [`crate::syntax::Edit`] or [`crate::syntax::History`] and produces a
//! new immutable [`crate::syntax::File`], so undo and redo work cleanly.

#[macro_use]
mod style;

mod annotation;
mod annotation_edit;
mod appearance;
mod canvas;
mod error;
mod fonts;
mod form;
mod interact;
mod layout;
mod multifill;
mod read;
mod rich;
mod script;
mod tag_editor;

pub use annotation::{
    Annotation, AnnotationKind, CaptionPosition, LineDetails, ReplyType, Review, ReviewState,
    Sound, annotations,
};
pub use annotation_edit::{
    AnnotationEdit, OverlayFill, PopupState, delete_annotation, make_editable, set_popup,
};
pub use appearance::{
    Appearances, AttachmentIcon, PaintedPath, SoundIcon, StampContent, StandardStamp, TextIcon,
};
pub use error::InteractiveError;
pub use form::{
    AppearanceCharacteristics, ButtonIconSlot, CaptionLayout, ChoiceOption, ExportFilter, Field,
    FieldEdit, FieldKind, FieldValue, Form, FormEdit, HttpMethod, IconFit, IconScaleType,
    IconScaleWhen, InteractiveAppearances, NeedAppearances, ResetScope, SignatureFlags,
    SubmitFlags, SubmitFormat, SubmitOptions, SubmittedData, Widget, WritePolicy, XfaPacket,
    export_values, parse_url_encoded_values, parse_xfdf_values, submit_data,
};
pub use interact::{
    CaretDirection, ChoiceSelectionMode, ChoiceSession, FocusScope, HitTarget, Interaction,
    InteractionOutcome, SelectionMode, TabDirection, TabOrder, TextSession, hit_test, hit_test_all,
    hit_test_user_space, next_focusable, tab_order,
};
pub use multifill::{
    FlattenMode, MultifillOptions, UnknownFieldPolicy, multifill_forms, parse_csv_records,
    parse_json_records,
};
pub use rich::{RichParagraph, RichRun, RichStyle, RichText, TextDirection};
pub use script::{
    ActionEffect, AnnotActionKind, CommitOutcome, DocActionKind, FormScriptHost, KeystrokeInput,
    KeystrokeOutcome, MailRequest, PageActionKind, PrintRequest, RefusingFormHost, ScriptConfig,
    ScriptEngine, ScriptMode, SubmitRequest,
};
pub use style::{
    AnnotationFlags, Border, BorderEffect, BorderStyle, Color, DefaultAppearance, FieldFlags,
    Highlight, LineEnding, TextAlign,
};
pub use tag_editor::{
    AutoTagOptions, AutoTagReport, TagEditor, TagNode, TagNodeId, TagOverwritePolicy, auto_tag_pdf,
};

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<ActionEffect>();
    assert_shared::<AnnotActionKind>();
    assert_shared::<Annotation>();
    assert_shared::<AnnotationFlags>();
    assert_shared::<AnnotationKind>();
    assert_shared::<AppearanceCharacteristics>();
    assert_shared::<AttachmentIcon>();
    assert_shared::<Border>();
    assert_shared::<BorderEffect>();
    assert_shared::<BorderStyle>();
    assert_shared::<ButtonIconSlot>();
    assert_shared::<CaptionLayout>();
    assert_shared::<CaptionPosition>();
    assert_shared::<CaretDirection>();
    assert_shared::<ChoiceOption>();
    assert_shared::<ChoiceSelectionMode>();
    assert_shared::<ChoiceSession>();
    assert_shared::<Color>();
    assert_shared::<CommitOutcome>();
    assert_shared::<DefaultAppearance>();
    assert_shared::<DocActionKind>();
    assert_shared::<ExportFilter>();
    assert_shared::<Field>();
    assert_shared::<FieldFlags>();
    assert_shared::<FieldKind>();
    assert_shared::<FieldValue>();
    assert_shared::<FocusScope>();
    assert_shared::<Form>();
    assert_shared::<Highlight>();
    assert_shared::<HitTarget>();
    assert_shared::<HttpMethod>();
    assert_shared::<IconFit>();
    assert_shared::<IconScaleType>();
    assert_shared::<IconScaleWhen>();
    assert_shared::<Interaction>();
    assert_shared::<InteractionOutcome>();
    assert_shared::<InteractiveAppearances>();
    assert_shared::<InteractiveError>();
    assert_shared::<KeystrokeInput>();
    assert_shared::<KeystrokeOutcome>();
    assert_shared::<LineDetails>();
    assert_shared::<LineEnding>();
    assert_shared::<MailRequest>();
    assert_shared::<NeedAppearances>();
    assert_shared::<OverlayFill>();
    assert_shared::<PageActionKind>();
    assert_shared::<PaintedPath>();
    assert_shared::<PopupState>();
    assert_shared::<PrintRequest>();
    assert_shared::<RefusingFormHost>();
    assert_shared::<ReplyType>();
    assert_shared::<Review>();
    assert_shared::<ReviewState>();
    assert_shared::<RichParagraph>();
    assert_shared::<RichRun>();
    assert_shared::<RichStyle>();
    assert_shared::<RichText>();
    assert_shared::<ScriptConfig>();
    assert_shared::<ScriptMode>();
    assert_shared::<SelectionMode>();
    assert_shared::<SignatureFlags>();
    assert_shared::<Sound>();
    assert_shared::<SoundIcon>();
    assert_shared::<StampContent>();
    assert_shared::<StandardStamp>();
    assert_shared::<SubmitFlags>();
    assert_shared::<SubmitFormat>();
    assert_shared::<SubmitRequest>();
    assert_shared::<SubmittedData>();
    assert_shared::<TabDirection>();
    assert_shared::<TabOrder>();
    assert_shared::<TextAlign>();
    assert_shared::<TextDirection>();
    assert_shared::<TextIcon>();
    assert_shared::<TextSession>();
    assert_shared::<Widget>();
    assert_shared::<WritePolicy>();
    assert_shared::<XfaPacket>();
};

#[cfg(test)]
pub(super) mod testing {
    use std::sync::Arc;

    use rupdf_font::FontLibrary;
    use rupdf_font::cmap::NoCMaps;

    use super::appearance::Appearances;
    use super::canvas::unwrap_layer;
    use super::read;
    use crate::resource::LoaderOptions;
    use crate::syntax::{Dict, Edit, File, ObjRef, Object};

    /// Creates a minimal one-page PDF document with a 200 by 200 point media box.
    pub(super) fn one_page() -> File {
        let mut edit = Edit::new(&File::empty());
        let mut page = Dict::new();
        page.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(200),
                Object::Int(200),
            ],
        );
        edit.insert_page(0, page).expect("inserts page");
        edit.commit()
    }

    /// Creates an [`Appearances`] builder with an empty font library so tests never scan system
    /// fonts.
    pub(super) fn appearances() -> Appearances {
        Appearances::new(LoaderOptions {
            fonts: Arc::new(FontLibrary::new()),
            cmaps: Arc::new(NoCMaps),
        })
    }

    /// Returns the decoded normal appearance stream content of annotation `id`, unwrapping any
    /// transparency layer created by [`super::canvas::layered`].
    pub(super) fn content_of(edit: &Edit, id: ObjRef) -> String {
        let file = edit.file();
        let object = file.object(id);
        let Some(dict) = object.as_dict() else {
            return String::new();
        };
        let ap = read::dict(file, dict, "AP");
        let target = match ap.get("N") {
            Some(Object::Reference(r)) => match file.object(*r) {
                Object::Stream(_) => Some(*r),
                Object::Dict(states) => state_stream_ref(file, dict, &states),
                _ => None,
            },
            Some(Object::Dict(states)) => state_stream_ref(file, dict, states),
            _ => None,
        };
        let Some(form_ref) = target else {
            return String::new();
        };
        let inner_ref = unwrap_layer(edit, form_ref).unwrap_or(form_ref);
        let stream_obj = file.object(inner_ref);
        let Some(stream) = stream_obj.as_stream() else {
            return String::new();
        };
        String::from_utf8_lossy(&file.stream_bytes(stream).data).into_owned()
    }

    fn state_stream_ref(file: &File, annot: &Dict, states: &Dict) -> Option<ObjRef> {
        if let Some(state) = read::name(file, annot, "AS")
            && let Some(r) = states
                .get_bytes(state.as_bytes())
                .and_then(Object::as_reference)
        {
            return Some(r);
        }
        states.iter().find_map(|(_, value)| value.as_reference())
    }

    #[test]
    fn undo_and_redo_preserve_interactive_edits() {
        use rupdf_core::Rect;

        use super::{
            AnnotationEdit, AnnotationKind, FieldKind, FieldValue, Form, FormEdit, WritePolicy,
            annotations,
        };
        use crate::syntax::History;

        let mut history = History::new(one_page());
        let mut edit = history.begin("add note and field");
        let mut looks = appearances();
        let note = AnnotationEdit::create(
            &mut edit,
            0,
            AnnotationKind::Text,
            Rect::new(10.0, 10.0, 30.0, 30.0),
        )
        .and_then(|mut a| {
            a.set_contents("Remember");
            a.finish(&mut looks)
        })
        .expect("note");
        let field = FormEdit::new(&mut edit)
            .create_field(
                0,
                "memo",
                FieldKind::Text,
                Rect::new(10.0, 50.0, 120.0, 70.0),
                &mut looks,
            )
            .expect("field");
        FormEdit::new(&mut edit)
            .set_value(
                field,
                &FieldValue::Text("v1".into()),
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )
            .expect("v1");
        looks.finish(&mut edit).expect("fonts");
        history.commit(edit).expect("commit 1");

        let mut edit2 = history.begin("update field");
        let mut looks2 = appearances();
        FormEdit::new(&mut edit2)
            .set_value(
                field,
                &FieldValue::Text("v2".into()),
                WritePolicy::EnforceReadOnly,
                &mut looks2,
            )
            .expect("v2");
        looks2.finish(&mut edit2).expect("fonts");
        history.commit(edit2).expect("commit 2");

        assert_eq!(
            Form::new(history.current())
                .find("memo")
                .expect("memo")
                .value(),
            FieldValue::Text("v2".into())
        );
        let undone = history.undo().expect("undo 1");
        assert_eq!(
            Form::new(undone).find("memo").expect("memo").value(),
            FieldValue::Text("v1".into())
        );
        let initial = history.undo().expect("undo 2");
        assert!(annotations(initial, 0).expect("page").is_empty());
        assert!(initial.object(note).is_null());
        let redone = history.redo().expect("redo");
        assert_eq!(annotations(redone, 0).expect("page").len(), 2);
    }
}
