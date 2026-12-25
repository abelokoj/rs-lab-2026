//! The checked operations that `guard.rs` puts into scripts.
//!
//! Each has a secret prefix and one letter:
//!
//! - `T(units)` counts one step and some allocations.
//! - `A(a, b, ...)` adds, and `J` joins the parts of a template.
//! - `R(object, key)` and `W(reference, value)` split `object[key] += value`.
//! - `Q(items)` copies what `...` spreads; `P(source)` and `N(object)` charge for listing keys.
//! - `V(parent)` checks the length of a prototype chain, and `K(key)` that of a name.
//! - `E(text)` rewrites text for `eval`.

use boa_engine::object::builtins::JsArray;
use boa_engine::property::PropertyKey;
use boa_engine::string::JsStr;
use boa_engine::value::PreferredType;
use boa_engine::{
    Context, JsArgs, JsNativeError, JsObject, JsResult, JsString, JsValue, js_string,
};

use crate::meter::{State, UNIT};
use crate::scope::{Refusal, rewrite};

type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

/// Longest prototype chain. The engine follows chains by recursion.
const MAX_CHAIN: usize = 100;
/// Longest computed name of a member.
const MAX_NAME: usize = 1024;

pub(crate) const HELPERS: &[(char, Native)] = &[
    ('T', tick),
    ('A', add_all),
    ('J', join_template),
    ('R', reference),
    ('W', append),
    ('Q', spread),
    ('P', charge_source),
    ('N', charge_chain),
    ('V', check_parent),
    ('K', check_name),
    ('E', check_eval),
];

fn tick(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    state.step(1)?;
    let units = args.get_or_undefined(0).as_number().unwrap_or(0.0);
    // Written by the rewriter, so never negative or large.
    state.grow((units as usize).saturating_mul(UNIT))?;
    Ok(JsValue::undefined())
}

fn add_all(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let mut sum = args.get_or_undefined(0).clone();
    for term in args.iter().skip(1) {
        sum = add(&state, &sum, term, cx)?;
    }
    Ok(sum)
}

fn add(state: &State, left: &JsValue, right: &JsValue, cx: &mut Context) -> JsResult<JsValue> {
    let _call = state.enter_native()?;
    if left.is_number() && right.is_number() {
        return left.add(right, cx);
    }
    let left = left.to_primitive(cx, PreferredType::Default)?;
    let right = right.to_primitive(cx, PreferredType::Default)?;
    if !left.is_string() && !right.is_string() {
        return left.add(&right, cx);
    }
    let left = left.to_string(cx)?;
    let right = right.to_string(cx)?;
    Ok(state.concat(&[left.as_str(), right.as_str()])?.into())
}

fn join_template(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let _call = state.enter_native()?;
    let texts = args.get_or_undefined(0).to_object(cx)?;
    let mut parts: Vec<JsString> = Vec::with_capacity(args.len() * 2);
    for index in 0..args.len() {
        let text = texts.get(index, cx)?;
        let Some(text) = text.as_string() else {
            return Err(JsNativeError::syntax()
                .with_message("invalid escape in template")
                .into());
        };
        parts.push(text);
        if let Some(value) = args.get(index + 1) {
            parts.push(value.to_string(cx)?);
        }
    }
    let parts: Vec<JsStr<'_>> = parts.iter().map(JsString::as_str).collect();
    Ok(state.concat(&parts)?.into())
}

fn reference(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    State::of(cx)?.grow(64)?;
    let object = args.get_or_undefined(0).to_object(cx)?;
    let key = args.get_or_undefined(1).to_property_key(cx)?;
    let value = object.get(key.clone(), cx)?;
    Ok(JsArray::from_iter([object.into(), JsValue::from(&key), value], cx).into())
}

fn append(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let parts = args.get_or_undefined(0).to_object(cx)?;
    let object = parts.get(0, cx)?.to_object(cx)?;
    let key = parts.get(1, cx)?.to_property_key(cx)?;
    let old = parts.get(2, cx)?;
    let value = add(&state, &old, args.get_or_undefined(1), cx)?;
    object.set(key, value.clone(), false, cx)?;
    Ok(value)
}

fn spread(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let items = args.get_or_undefined(0);
    if let Some(array) = items.as_object().filter(JsObject::is_array) {
        return Ok(copy_items(&state, &array, cx)?.into());
    }
    match state.drain.get() {
        Some(drain) => drain.call(&JsValue::undefined(), std::slice::from_ref(items), cx),
        None => Err(JsNativeError::error()
            .with_message("the runtime is not ready")
            .into()),
    }
}

/// The length of an array-like object.
pub(crate) fn length_of(object: &JsObject, cx: &mut Context) -> JsResult<usize> {
    let length = object.get(js_string!("length"), cx)?.to_length(cx)?;
    Ok(usize::try_from(length).unwrap_or(usize::MAX))
}

/// Copies the items of an array-like object into a new array.
pub(crate) fn copy_items(state: &State, from: &JsObject, cx: &mut Context) -> JsResult<JsArray> {
    let items = items_of(state, from, cx)?;
    state.grow(items.len().saturating_mul(16).saturating_add(64))?;
    Ok(JsArray::from_iter(items, cx))
}

/// Reads the items of an array-like object for a moment.
pub(crate) fn items_of(state: &State, from: &JsObject, cx: &mut Context) -> JsResult<Vec<JsValue>> {
    let length = length_of(from, cx)?;
    state.check_size(length.saturating_mul(16))?;
    let mut items = Vec::new();
    for index in 0..length {
        items.push(from.get(index, cx)?);
    }
    Ok(items)
}

/// Charges for a list of the object's own properties, and for objects made from it.
pub(crate) fn charge_keys(state: &State, value: &JsValue, cx: &mut Context) -> JsResult<()> {
    let count = if let Some(text) = value.as_string() {
        text.len()
    } else if let Some(object) = value.as_object() {
        // The engine would list one key for each character of a string object.
        let text_length = object
            .downcast_ref::<JsString>()
            .map_or(0, |text| text.len());
        state.grow(text_length.saturating_mul(64))?;
        object.own_property_keys(cx)?.len()
    } else {
        0
    };
    state.step(count / 4)?;
    state.grow(count.saturating_mul(64))
}

fn charge_source(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let source = args.get_or_undefined(0);
    charge_keys(&state, source, cx)?;
    Ok(source.clone())
}

fn charge_chain(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let object = args.get_or_undefined(0);
    charge_keys(&state, object, cx)?;
    let mut parent = object.as_object().and_then(|object| object.prototype());
    while let Some(next) = parent {
        state.step(1)?;
        parent = next.prototype();
        charge_keys(&state, &next.into(), cx)?;
    }
    Ok(object.clone())
}

/// Checks that an object can safely be the prototype of a new one.
pub(crate) fn check_chain(state: &State, value: &JsValue, limit: usize) -> JsResult<()> {
    let mut parent = value.as_object();
    for _ in 0..limit {
        match parent {
            Some(next) => parent = next.prototype(),
            None => return state.step(1),
        }
    }
    Err(JsNativeError::range()
        .with_message("prototype chain is too long")
        .into())
}

fn check_parent(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let parent = args.get_or_undefined(0);
    check_chain(&state, parent, MAX_CHAIN)?;
    if let Some(function) = parent.as_callable() {
        let prototype = function.get(js_string!("prototype"), cx)?;
        check_chain(&state, &prototype, MAX_CHAIN)?;
    }
    Ok(parent.clone())
}

fn check_name(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let key = args.get_or_undefined(0).to_property_key(cx)?;
    if let PropertyKey::String(name) = &key
        && name.len() > MAX_NAME
    {
        return Err(JsNativeError::range()
            .with_message("name of a member is too long")
            .into());
    }
    Ok(JsValue::from(&key))
}

fn check_eval(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let value = args.get_or_undefined(0);
    let Some(text) = value.as_string() else {
        return Ok(value.clone());
    };
    let Ok(text) = text.to_std_string() else {
        return Err(JsNativeError::syntax()
            .with_message("text is not valid Unicode")
            .into());
    };
    let rewritten = rewrite(&state, &text).map_err(|refusal| match refusal {
        Refusal::Guard(error) => JsNativeError::syntax().with_message(error.message).into(),
        Refusal::Limit(error) => error,
    })?;
    let rewritten = state.text(&rewritten)?;
    state.approve(rewritten.clone());
    Ok(rewritten.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_one_helper_for_each_letter() {
        let letters: std::collections::HashSet<char> =
            HELPERS.iter().map(|(letter, _)| *letter).collect();
        assert_eq!(letters.len(), HELPERS.len());
    }
}
