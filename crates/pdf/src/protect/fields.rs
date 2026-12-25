//! Finding form fields, for signatures, data exchange, and baking.

use std::collections::HashSet;
use std::sync::Arc;

use crate::syntax::{Dict, File, Name, ObjRef, Object};

/// Nested fields. Real forms have fewer than ten levels.
const MAX_DEPTH: usize = 64;

/// Fields read from one document.
const MAX_FIELDS: usize = 1_000_000;

/// A field that holds a value, with what it inherits.
#[derive(Debug, Clone)]
pub(super) struct Field {
    /// The object of the field, unless it is stored inside another.
    pub(super) id: Option<ObjRef>,
    /// The names of the field and those above it, joined with dots.
    pub(super) name: String,
    /// `Tx`, `Btn`, `Ch`, or `Sig`.
    pub(super) kind: Option<Name>,
    /// The value as stored, which may be a reference.
    pub(super) value: Object,
    /// The field dictionary itself.
    pub(super) dict: Arc<Dict>,
    /// Where the field shows. A field with one place is often its own widget.
    pub(super) widgets: Vec<(Option<ObjRef>, Arc<Dict>)>,
}

impl Field {
    /// Returns whether the field is of this kind, such as `Sig`.
    pub(super) fn is(&self, kind: &str) -> bool {
        self.kind.as_ref().is_some_and(|found| *found == kind)
    }
}

/// What fields take over from those above them.
#[derive(Clone, Default)]
struct Inherited {
    name: String,
    kind: Option<Name>,
    value: Object,
}

/// Returns the form dictionary, or an empty one.
pub(super) fn form(file: &File) -> Dict {
    let form = file.get(&file.root(), "AcroForm");
    form.as_dict().cloned().unwrap_or_default()
}

/// Lists the fields that hold values, in the order of the file.
pub(super) fn read_fields(file: &File) -> Vec<Field> {
    let roots = file.get(&form(file), "Fields");
    let roots = roots.as_array().unwrap_or_default();
    let mut waiting: Vec<(Object, Inherited, usize)> = roots
        .iter()
        .rev()
        .map(|field| (field.clone(), Inherited::default(), 0))
        .collect();
    let mut visited = HashSet::new();
    let mut fields = Vec::new();
    while let Some((object, above, depth)) = waiting.pop() {
        let id = object.as_reference();
        if depth > MAX_DEPTH
            || fields.len() >= MAX_FIELDS
            || id.is_some_and(|id| !visited.insert(id.number))
        {
            continue;
        }
        let Object::Dict(dict) = file.resolve(&object) else {
            continue;
        };
        let own_name = file.get(&dict, "T");
        let own_name = own_name.as_string().map(|name| name.to_text());
        let here = Inherited {
            name: match own_name {
                Some(own) if above.name.is_empty() => own,
                Some(own) => format!("{}.{own}", above.name),
                None => above.name,
            },
            kind: file.get(&dict, "FT").as_name().cloned().or(above.kind),
            value: dict.get("V").cloned().unwrap_or(above.value),
        };
        let kids = file.get(&dict, "Kids");
        let kids = kids.as_array().unwrap_or_default();
        let (below, widgets): (Vec<&Object>, Vec<&Object>) = kids.iter().partition(|kid| {
            let kid = file.resolve(kid);
            kid.as_dict().is_some_and(|kid| kid.contains_key("T"))
        });
        if !below.is_empty() {
            let below = below.into_iter().rev();
            waiting.extend(below.map(|kid| (kid.clone(), here.clone(), depth + 1)));
            continue;
        }
        let mut found: Vec<_> = widgets
            .into_iter()
            .filter_map(|widget| match file.resolve(widget) {
                Object::Dict(dict) => Some((widget.as_reference(), dict)),
                _ => None,
            })
            .collect();
        if found.is_empty() && dict.contains_key("Rect") {
            found.push((id, Arc::clone(&dict)));
        }
        fields.push(Field {
            id,
            name: here.name,
            kind: here.kind,
            value: here.value,
            dict,
            widgets: found,
        });
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::super::testing::open_text;
    use super::*;

    #[test]
    fn fields_inherit_and_cycles_end() {
        let file = open_text(
            "1 0 obj<</Type/Catalog/Pages 2 0 R/AcroForm<</Fields[4 0 R]>>>>endobj \
             2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1/MediaBox[0 0 9 9]>>endobj \
             3 0 obj<</Type/Page/Parent 2 0 R>>endobj \
             4 0 obj<</T(a)/FT/Tx/V(x)/Kids[5 0 R 6 0 R 4 0 R]>>endobj \
             5 0 obj<</T(b)/Kids[7 0 R]>>endobj 6 0 obj<</T(c)/V(y)/Rect[0 0 1 1]>>endobj \
             7 0 obj<</Subtype/Widget/Rect[0 0 2 2]>>endobj",
        );
        let fields = read_fields(&file);
        let names: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
        assert_eq!(names, ["a.b", "a.c"]);
        assert!(
            fields
                .iter()
                .all(|field| field.is("Tx") && field.widgets.len() == 1)
        );
        assert_eq!(
            fields[0].value.as_string().expect("a value").as_bytes(),
            b"x"
        );
    }
}
