//! Values that cross between Rust and scripts.

use boa_engine::object::builtins::JsArray;
use boa_engine::value::JsVariant;
use boa_engine::{Context, JsNativeError, JsObject, JsResult, JsValue, js_string};

use crate::meter::{State, Stop};

/// How deeply arrays may be nested in a [`Value`].
const MAX_ARRAY_DEPTH: usize = 64;

/// A script value, independent of the engine.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Value {
    /// `undefined`
    #[default]
    Undefined,
    /// `null`
    Null,
    /// A truth value.
    Bool(bool),
    /// A number.
    Number(f64),
    /// Text. Half of a surrogate pair, which Rust cannot hold, becomes U+FFFD.
    String(String),
    /// A copy of an array. Changing it does not change the array of the script.
    Array(Vec<Self>),
    /// Any other object, or a function.
    Object(Object),
}

/// A handle to an object or function of a script.
///
/// It keeps the object alive, and is only valid with the runtime it came from. A host object that
/// stores a handle which leads back to itself is never freed.
#[derive(Debug, Clone, PartialEq)]
pub struct Object(pub(crate) JsObject);

impl Value {
    /// The number, if this is one.
    #[must_use]
    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Number(number) => Some(*number),
            _ => None,
        }
    }

    /// The text, if this is a string.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// The truth value, if this is one.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// The object, if this is one that is not an array.
    #[must_use]
    pub fn as_object(&self) -> Option<&Object> {
        match self {
            Self::Object(object) => Some(object),
            _ => None,
        }
    }

    /// Whether this is `undefined` or `null`.
    #[must_use]
    pub fn is_nullish(&self) -> bool {
        matches!(self, Self::Undefined | Self::Null)
    }

    /// Whether a condition would hold for this value.
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(value) => *value,
            Self::Number(number) => *number != 0.0 && !number.is_nan(),
            Self::String(text) => !text.is_empty(),
            Self::Array(_) | Self::Object(_) => true,
        }
    }

    pub(crate) fn from_js(value: &JsValue, state: &State, cx: &mut Context) -> JsResult<Self> {
        Self::read(value, state, cx, 0)
    }

    fn read(value: &JsValue, state: &State, cx: &mut Context, depth: usize) -> JsResult<Self> {
        Ok(match value.variant() {
            JsVariant::Undefined => Self::Undefined,
            JsVariant::Null => Self::Null,
            JsVariant::Boolean(value) => Self::Bool(value),
            JsVariant::Float64(number) => Self::Number(number),
            JsVariant::Integer32(number) => Self::Number(f64::from(number)),
            JsVariant::String(text) => {
                state.check_size(text.len().saturating_mul(3))?;
                Self::String(text.to_std_string_lossy())
            }
            JsVariant::Object(object) if object.is_array() => {
                if depth >= MAX_ARRAY_DEPTH {
                    return Err(state.halt(Stop::Depth));
                }
                let length = object.get(js_string!("length"), cx)?.to_length(cx)?;
                let length = usize::try_from(length).unwrap_or(usize::MAX);
                state.grow(length.saturating_mul(size_of::<Self>()))?;
                let mut items = Vec::new();
                for index in 0..length {
                    let item = object.get(index, cx)?;
                    items.push(Self::read(&item, state, cx, depth + 1)?);
                }
                Self::Array(items)
            }
            JsVariant::Object(object) => Self::Object(Object(object)),
            JsVariant::Symbol(_) | JsVariant::BigInt(_) => {
                return Err(JsNativeError::typ()
                    .with_message("symbols cannot leave the script")
                    .into());
            }
        })
    }

    pub(crate) fn to_js(&self, state: &State, cx: &mut Context) -> JsResult<JsValue> {
        self.write(state, cx, 0)
    }

    fn write(&self, state: &State, cx: &mut Context, depth: usize) -> JsResult<JsValue> {
        Ok(match self {
            Self::Undefined => JsValue::undefined(),
            Self::Null => JsValue::null(),
            Self::Bool(value) => JsValue::new(*value),
            Self::Number(number) => JsValue::new(*number),
            Self::String(text) => JsValue::new(state.text(text)?),
            Self::Array(items) => {
                if depth >= MAX_ARRAY_DEPTH {
                    return Err(state.halt(Stop::Depth));
                }
                state.grow(items.len().saturating_mul(16).saturating_add(64))?;
                let items: Vec<JsValue> = items
                    .iter()
                    .map(|item| item.write(state, cx, depth + 1))
                    .collect::<JsResult<_>>()?;
                JsArray::from_iter(items, cx).into()
            }
            Self::Object(object) => JsValue::new(object.0.clone()),
        })
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Number(value)
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::Number(f64::from(value))
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<Object> for Value {
    fn from(value: Object) -> Self {
        Self::Object(value)
    }
}

impl From<Vec<Self>> for Value {
    fn from(value: Vec<Self>) -> Self {
        Self::Array(value)
    }
}

/// `None` becomes `null`.
impl<T: Into<Self>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}
