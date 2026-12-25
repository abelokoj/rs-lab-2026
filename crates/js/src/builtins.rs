//! Reduces the engine's built-in objects to those that are safe, and replaces the others.
//!
//! The engine's own functions run natively, where no step is counted, and call each other without
//! using its recursion limit. So only the names listed here survive. Functions that read their
//! receiver are wrapped to bound native recursion and to charge for their work, and functions that
//! call back into scripts are written in `prelude.js`.

use boa_engine::object::FunctionObjectBuilder;
use boa_engine::object::builtins::{JsArray, JsFunction};
use boa_engine::property::{PropertyDescriptor, PropertyKey};
use boa_engine::string::JsStr;
use boa_engine::{
    Context, JsArgs, JsNativeError, JsObject, JsResult, JsString, JsSymbol, JsValue,
    NativeFunction, Source, js_string,
};

use crate::class::hidden;
use crate::guard;
use crate::helpers::{HELPERS, charge_keys, check_chain, copy_items, items_of, length_of};
use crate::meter::{Matching, State, byte_length};
use crate::regex::{Captures, Program, Text};
use crate::scope::Scope;

const PRELUDE: &str = include_str!("prelude.js");
/// Nesting allowed in the prelude, whatever limit the application sets.
const PRELUDE_DEPTH: usize = 256;
/// Arguments one call through `apply` may pass.
const MAX_ARGUMENTS: usize = 1 << 16;
/// Characters in the description of a symbol, which the engine copies without telling.
const MAX_DESCRIPTION: usize = 256;
/// Nesting of the text given to `JSON.parse`, which the engine reads by recursion.
const MAX_JSON_DEPTH: usize = 64;
/// Bounds on `Object.setPrototypeOf`, which can join chains that were short when checked.
const MAX_RELINKED_CHAIN: usize = 16;
const MAX_RELINKS: u32 = 32;

/// Names that stay on every object.
const ALWAYS: &str = "length name prototype";

/// The names that stay on each object, given as an expression. `@@` marks a symbol.
const ALLOWED: &[(&str, &str)] = &[
    (
        "Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]()))",
        "@@iterator",
    ),
    (
        "Object.getPrototypeOf([][Symbol.iterator]())",
        "next @@toStringTag",
    ),
    (
        "Object.getPrototypeOf(new Map().entries())",
        "next @@toStringTag",
    ),
    (
        "Object.getPrototypeOf(new Set().values())",
        "next @@toStringTag",
    ),
    (
        "Object.getPrototypeOf(''[Symbol.iterator]())",
        "next @@toStringTag",
    ),
    ("Array", "from isArray of"),
    (
        "Array.prototype",
        "at concat constructor entries every fill filter find findIndex findLast findLastIndex \
         flat flatMap forEach includes indexOf join keys lastIndexOf map pop push reduce \
         reduceRight reverse shift slice some sort splice toLocaleString toReversed toSorted \
         toSpliced toString unshift values with @@iterator",
    ),
    (
        "Object",
        "assign create defineProperties defineProperty entries freeze fromEntries \
         getOwnPropertyDescriptor getOwnPropertyDescriptors getOwnPropertyNames \
         getOwnPropertySymbols getPrototypeOf hasOwn is isExtensible isFrozen isSealed keys \
         preventExtensions seal setPrototypeOf values",
    ),
    (
        "Object.prototype",
        "constructor hasOwnProperty isPrototypeOf propertyIsEnumerable toLocaleString toString \
         valueOf",
    ),
    ("Function", ""),
    (
        "Function.prototype",
        "apply bind call constructor toString @@hasInstance",
    ),
    ("String", "fromCharCode fromCodePoint raw"),
    (
        "String.prototype",
        "at charAt charCodeAt codePointAt concat constructor endsWith includes indexOf \
         lastIndexOf localeCompare match matchAll normalize padEnd padStart repeat replace \
         replaceAll search slice split startsWith substr substring toLocaleLowerCase \
         toLocaleUpperCase toLowerCase toString toUpperCase trim trimEnd trimStart valueOf \
         @@iterator",
    ),
    (
        "Number",
        "EPSILON MAX_SAFE_INTEGER MAX_VALUE MIN_SAFE_INTEGER MIN_VALUE NEGATIVE_INFINITY NaN \
         POSITIVE_INFINITY isFinite isInteger isNaN isSafeInteger parseFloat parseInt",
    ),
    (
        "Number.prototype",
        "constructor toExponential toFixed toLocaleString toPrecision toString valueOf",
    ),
    ("Boolean", ""),
    ("Boolean.prototype", "constructor toString valueOf"),
    (
        "Symbol",
        "for hasInstance isConcatSpreadable iterator keyFor toPrimitive toStringTag unscopables",
    ),
    (
        "Symbol.prototype",
        "constructor description toString valueOf @@toPrimitive @@toStringTag",
    ),
    (
        "Math",
        "E LN10 LN2 LOG10E LOG2E PI SQRT1_2 SQRT2 abs acos acosh asin asinh atan atan2 atanh cbrt \
         ceil clz32 cos cosh exp expm1 floor fround hypot imul log log10 log1p log2 max min pow \
         random round sign sin sinh sqrt tan tanh trunc @@toStringTag",
    ),
    ("JSON", "parse stringify @@toStringTag"),
    ("Date", "UTC now parse"),
    (
        "Date.prototype",
        "constructor getDate getDay getFullYear getHours getMilliseconds getMinutes getMonth \
         getSeconds getTime getTimezoneOffset getUTCDate getUTCDay getUTCFullYear getUTCHours \
         getUTCMilliseconds getUTCMinutes getUTCMonth getUTCSeconds getYear setDate setFullYear \
         setHours setMilliseconds setMinutes setMonth setSeconds setTime setUTCDate \
         setUTCFullYear setUTCHours setUTCMilliseconds setUTCMinutes setUTCMonth setUTCSeconds \
         setYear toDateString toGMTString toISOString toJSON toLocaleDateString toLocaleString \
         toLocaleTimeString toString toTimeString toUTCString valueOf @@toPrimitive",
    ),
    ("RegExp", ""),
    (
        "RegExp.prototype",
        "constructor dotAll exec flags global hasIndices ignoreCase multiline source sticky test \
         toString unicode unicodeSets",
    ),
    ("Map", ""),
    (
        "Map.prototype",
        "clear constructor delete entries forEach get has keys set size values @@iterator \
         @@toStringTag",
    ),
    ("Set", ""),
    (
        "Set.prototype",
        "add clear constructor delete entries forEach has keys size values @@iterator \
         @@toStringTag",
    ),
    ("WeakMap", ""),
    (
        "WeakMap.prototype",
        "constructor delete get has set @@toStringTag",
    ),
    ("WeakSet", ""),
    (
        "WeakSet.prototype",
        "add constructor delete has @@toStringTag",
    ),
    ("Error", ""),
    ("Error.prototype", "constructor message toString"),
    ("EvalError", ""),
    ("EvalError.prototype", "constructor message"),
    ("RangeError", ""),
    ("RangeError.prototype", "constructor message"),
    ("ReferenceError", ""),
    ("ReferenceError.prototype", "constructor message"),
    ("SyntaxError", ""),
    ("SyntaxError.prototype", "constructor message"),
    ("TypeError", ""),
    ("TypeError.prototype", "constructor message"),
    ("URIError", ""),
    ("URIError.prototype", "constructor message"),
    (
        "globalThis",
        "Array Boolean Date Error EvalError Function Infinity JSON Map Math NaN Number Object \
         RangeError ReferenceError RegExp Set String Symbol SyntaxError TypeError URIError WeakMap \
         WeakSet decodeURI decodeURIComponent encodeURI encodeURIComponent escape eval globalThis \
         isFinite isNaN parseFloat parseInt undefined unescape",
    ),
];

/// How a wrapped function is checked and charged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    /// Only bounds native recursion.
    Read,
    /// The same, and the result may be a new string.
    Name,
    /// Text in, a part of it out.
    Cut,
    /// Text in, as much text out.
    Convert,
    Search,
    Repeat,
    Pad,
    /// Reads a whole array. Other lists are copied first, so that their length is fixed.
    Scan,
    /// Changes an array.
    Edit,
    Push,
    Fill,
    /// Lists the keys of the first argument.
    Keys,
    /// Lists the keys of the arguments after the first.
    Sources,
    /// Escapes or unescapes the first argument.
    Escape,
    /// Makes a symbol.
    Describe,
    /// Adds an entry to a collection or a property to an object.
    Insert,
    /// Makes an object with this prototype.
    Create,
    /// Changes the prototype of an object.
    Relink,
}

const WRAPPED: &[(&str, &str, Rule)] = &[
    ("Array.prototype", "at", Rule::Read),
    (
        "Array.prototype",
        "includes indexOf lastIndexOf",
        Rule::Scan,
    ),
    (
        "Array.prototype",
        "reverse shift splice unshift",
        Rule::Edit,
    ),
    ("Array.prototype", "pop push", Rule::Push),
    ("Array.prototype", "fill", Rule::Fill),
    ("Object.prototype", "toString", Rule::Name),
    (
        "Object",
        "defineProperties entries freeze getOwnPropertyDescriptors getOwnPropertyNames \
         getOwnPropertySymbols isFrozen isSealed keys seal values",
        Rule::Keys,
    ),
    ("Object", "assign", Rule::Sources),
    ("Object", "defineProperty", Rule::Insert),
    ("Map.prototype", "set", Rule::Insert),
    ("Set.prototype", "add", Rule::Insert),
    ("WeakMap.prototype", "set", Rule::Insert),
    ("WeakSet.prototype", "add", Rule::Insert),
    ("Object", "create", Rule::Create),
    ("Object", "setPrototypeOf", Rule::Relink),
    (
        "String.prototype",
        "at charAt charCodeAt codePointAt slice substr substring trim trimEnd trimStart",
        Rule::Cut,
    ),
    (
        "String.prototype",
        "localeCompare normalize toLocaleLowerCase toLocaleUpperCase toLowerCase toUpperCase",
        Rule::Convert,
    ),
    (
        "String.prototype",
        "endsWith includes indexOf lastIndexOf startsWith",
        Rule::Search,
    ),
    ("String.prototype", "repeat", Rule::Repeat),
    ("String.prototype", "padEnd padStart", Rule::Pad),
    ("Symbol", "for", Rule::Describe),
    (
        "globalThis",
        "decodeURI decodeURIComponent encodeURI encodeURIComponent escape unescape",
        Rule::Escape,
    ),
    ("globalThis", "Symbol", Rule::Describe),
];

type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

/// Functions written in Rust that take the place of the engine's.
const REPLACED: &[(&str, &str, usize, Native)] = &[
    ("Array.prototype", "join", 1, array_join),
    ("Array.prototype", "slice", 2, array_slice),
    ("Function.prototype", "apply", 2, function_apply),
    ("Function.prototype", "call", 1, function_call),
    ("Function.prototype", "toString", 0, function_text),
    ("Math", "random", 0, math_random),
];

/// Natives for `prelude.js`.
const NATIVES: &[(&str, Native)] = &[
    ("apply", native_apply),
    ("call", native_call),
    ("charLength", native_char_length),
    ("cut", native_cut),
    ("exec", native_exec),
    ("expand", native_expand),
    ("fail", native_fail),
    ("failRange", native_fail_range),
    ("find", native_find),
    ("flags", native_flags),
    ("integer", native_integer),
    ("isIterable", native_is_iterable),
    ("isRegExp", native_is_regexp),
    ("items", native_items),
    ("join", native_join),
    ("length", native_length),
    ("object", native_object),
    ("quote", native_quote),
    ("self", native_self),
    ("split", native_split),
    ("text", native_text),
    ("toLength", native_to_length),
    ("unbox", native_unbox),
];

/// Functions of the engine that `prelude.js` calls with the receiver as first argument.
const UNBOUND: &[(&str, &str)] = &[
    ("values", "Array.prototype.values"),
    ("mapEntries", "Map.prototype.entries"),
    ("setValues", "Set.prototype.values"),
];

/// Properties of a regular expression, in the order of [`State::regex_getters`], with the letter
/// of each flag.
const REGEX_PARTS: &[(&str, char)] = &[
    ("source", ' '),
    ("hasIndices", 'd'),
    ("global", 'g'),
    ("ignoreCase", 'i'),
    ("multiline", 'm'),
    ("dotAll", 's'),
    ("unicode", 'u'),
    ("unicodeSets", 'v'),
    ("sticky", 'y'),
];

/// Prepares a new engine.
pub(crate) fn install(scope: &mut Scope<'_>) -> JsResult<()> {
    let state = scope.state.clone();
    let cx = &mut *scope.cx;
    let global = cx.global_object();

    let mut getters = Vec::new();
    for (name, _) in REGEX_PARTS {
        getters.push(object_at(&regex_getter(name), cx)?);
    }
    // Set once, by this function.
    let _ = state.regex_getters.set(getters);
    let flags_getter = object_at(&regex_getter("flags"), cx)?;
    let natives = JsObject::with_null_proto();
    for (name, path) in UNBOUND {
        let original = object_at(path, cx)?;
        let native = NativeFunction::from_copy_closure_with_captures(
            |_, args, original: &JsObject, cx| {
                original.call(
                    args.get_or_undefined(0),
                    args.get(1..).unwrap_or_default(),
                    cx,
                )
            },
            original,
        );
        define(&natives, name, build(native, name, 1, cx), cx)?;
    }
    let original_parse = object_at("JSON.parse", cx)?;
    let parse = NativeFunction::from_copy_closure_with_captures(json_parse, original_parse);
    define(&natives, "parse", build(parse, "parse", 1, cx), cx)?;

    // Every object must be found before the names that lead to it are removed.
    let mut allowed = Vec::new();
    for (path, names) in ALLOWED {
        allowed.push((object_at(path, cx)?, *names));
    }
    for (object, names) in &allowed {
        prune(object, names, cx)?;
    }

    for (path, names, rule) in WRAPPED {
        let object = object_at(path, cx)?;
        for name in names.split_whitespace() {
            let original = object_at(&format!("{path}.{name}"), cx)?;
            let wrapped = wrap(&original, name, *rule, cx)?;
            define(&object, name, wrapped, cx)?;
        }
    }
    replace_symbol(&allowed, cx)?;
    let iterate = object_at("String.prototype[Symbol.iterator]", cx)?;
    let iterate = wrap(&iterate, "[Symbol.iterator]", Rule::Cut, cx)?;
    object_at("String.prototype", cx)?.define_property_or_throw(
        JsSymbol::iterator(),
        hidden(iterate.into()),
        cx,
    )?;
    let prototype = object_at("RegExp.prototype", cx)?;
    for (name, getter) in [("flags", flags_getter), ("source", first_getter(&state)?)] {
        let getter = wrap(&getter, name, Rule::Name, cx)?;
        let descriptor = PropertyDescriptor::builder()
            .get(getter)
            .enumerable(false)
            .configurable(true);
        prototype.define_property_or_throw(JsString::from(name), descriptor, cx)?;
    }
    for (path, name, length, native) in REPLACED {
        let object = object_at(path, cx)?;
        let function = build(NativeFunction::from_fn_ptr(*native), name, *length, cx);
        define(&object, name, function, cx)?;
    }
    replace_regexp(&natives, cx)?;

    for (name, native) in NATIVES {
        let function = build(NativeFunction::from_fn_ptr(*native), name, 0, cx);
        define(&natives, name, function, cx)?;
    }
    for (name, path) in [
        ("isArray", "Array.isArray"),
        ("keys", "Object.keys"),
        ("min", "Math.min"),
    ] {
        let function = object_at(path, cx)?;
        define(&natives, name, function, cx)?;
    }

    define_helpers(&state, &global, cx)?;
    let Ok(prelude) = guard::rewrite(PRELUDE, &state.prefix, PRELUDE_DEPTH) else {
        return Err(broken("the prelude is not a valid script"));
    };
    let prelude = object_at(&prelude, cx)?;
    let parts = prelude.call(&JsValue::undefined(), &[natives.into()], cx)?;
    let Some(parts) = parts.as_object() else {
        return Err(broken("the prelude returned nothing"));
    };
    install_prelude(&state, &parts, cx)?;

    // The engine follows these two when it spreads an array, without counting.
    let iterator = PropertyKey::from(JsSymbol::iterator());
    lock(&object_at("Array.prototype", cx)?, iterator, cx)?;
    let array_iterator = object_at("Object.getPrototypeOf([][Symbol.iterator]())", cx)?;
    lock(&array_iterator, js_string!("next").into(), cx)
}

fn broken(message: &'static str) -> boa_engine::JsError {
    JsNativeError::error().with_message(message).into()
}

/// Evaluates an expression of ours that gives an object.
fn object_at(expression: &str, cx: &mut Context) -> JsResult<JsObject> {
    let value = cx.eval(Source::from_bytes(expression))?;
    value.as_object().ok_or_else(|| {
        JsNativeError::error()
            .with_message(format!("the engine has no object {expression}"))
            .into()
    })
}

fn regex_getter(name: &str) -> String {
    format!("Object.getOwnPropertyDescriptor(RegExp.prototype, '{name}').get")
}

fn first_getter(state: &State) -> JsResult<JsObject> {
    let getter = state
        .regex_getters
        .get()
        .and_then(|getters| getters.first())
        .cloned();
    getter.ok_or_else(|| broken("the engine has no regular expressions"))
}

fn build(native: NativeFunction, name: &str, length: usize, cx: &Context) -> JsFunction {
    FunctionObjectBuilder::new(cx.realm(), native)
        .name(JsString::from(name))
        .length(length)
        .build()
}

fn define(
    object: &JsObject,
    name: &str,
    value: impl Into<JsValue>,
    cx: &mut Context,
) -> JsResult<()> {
    object.define_property_or_throw(JsString::from(name), hidden(value.into()), cx)?;
    Ok(())
}

/// Makes a property read-only for good.
fn lock(object: &JsObject, key: PropertyKey, cx: &mut Context) -> JsResult<()> {
    let value = object.get(key.clone(), cx)?;
    let descriptor = PropertyDescriptor::builder()
        .value(value)
        .writable(false)
        .enumerable(false)
        .configurable(false);
    object.define_property_or_throw(key, descriptor, cx)?;
    Ok(())
}

/// Removes every property that is not listed.
fn prune(object: &JsObject, names: &str, cx: &mut Context) -> JsResult<()> {
    for key in object.own_property_keys(cx)? {
        let name = match &key {
            PropertyKey::String(name) => name.to_std_string_lossy(),
            PropertyKey::Index(index) => index.get().to_string(),
            PropertyKey::Symbol(symbol) => {
                let name = symbol
                    .description()
                    .unwrap_or_default()
                    .to_std_string_lossy();
                format!("@@{}", name.trim_start_matches("Symbol."))
            }
        };
        let mut kept = names.split_whitespace().chain(ALWAYS.split_whitespace());
        if kept.any(|kept| kept == name) {
            continue;
        }
        if let Err(error) = object.delete_property_or_throw(key.clone(), cx) {
            // Constants cannot be removed and do no harm.
            if object.get(key, cx)?.is_object() {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn wrap(original: &JsObject, name: &str, rule: Rule, cx: &mut Context) -> JsResult<JsFunction> {
    let length = length_of(original, cx)?;
    let native = NativeFunction::from_copy_closure_with_captures(
        move |this, args, original: &JsObject, cx| run(rule, this, args, original, cx),
        original.clone(),
    );
    Ok(build(native, name, length, cx))
}

fn receiver_text(this: &JsValue, cx: &mut Context) -> JsResult<JsString> {
    if this.is_null_or_undefined() {
        return Err(JsNativeError::typ()
            .with_message("this method needs a text")
            .into());
    }
    this.to_string(cx)
}

fn receiver_array(this: &JsValue) -> JsResult<JsObject> {
    this.as_object().filter(JsObject::is_array).ok_or_else(|| {
        JsNativeError::typ()
            .with_message("this method only works on arrays")
            .into()
    })
}

/// Checks and charges a call of one of the engine's functions, and runs it.
fn run(
    rule: Rule,
    this: &JsValue,
    args: &[JsValue],
    original: &JsObject,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let _call = state.enter_native()?;
    let mut this = this.clone();
    let mut args = args.to_vec();
    let first = args.first().cloned().unwrap_or_default();
    let mut new_first = None;
    match rule {
        Rule::Read | Rule::Name => {}
        Rule::Cut => this = receiver_text(&this, cx)?.into(),
        Rule::Convert => {
            let text = receiver_text(&this, cx)?;
            state.step(text.len() / 256)?;
            this = text.into();
        }
        Rule::Search => {
            let text = receiver_text(&this, cx)?;
            // The engine refuses a regular expression here.
            if !first.is_regexp() {
                let wanted = first.to_string(cx)?;
                let work = (text.len() / 256 + 1).saturating_mul(wanted.len() / 16 + 1);
                state.step(work)?;
                new_first = Some(wanted.into());
            }
            this = text.into();
        }
        Rule::Repeat => {
            let text = receiver_text(&this, cx)?;
            let count = first.to_number(cx)?;
            if count.is_finite() {
                state.check_size(byte_length(text.as_str()).saturating_mul(count as usize))?;
            }
            new_first = Some(JsValue::new(count));
            this = text.into();
        }
        Rule::Pad => {
            let text = receiver_text(&this, cx)?;
            let length = first.to_length(cx)?;
            let bytes = usize::try_from(length)
                .unwrap_or(usize::MAX)
                .saturating_mul(2);
            state.check_size(bytes)?;
            new_first = Some(JsValue::new(length));
            this = text.into();
        }
        Rule::Scan => {
            let list = this.to_object(cx)?;
            let list = if list.is_array() {
                list
            } else {
                copy_items(&state, &list, cx)?.into()
            };
            state.step(length_of(&list, cx)? / 8)?;
            this = list.into();
        }
        Rule::Edit | Rule::Push | Rule::Fill => {
            let length = length_of(&receiver_array(&this)?, cx)?;
            if rule != Rule::Push {
                state.step(length / 8)?;
            }
            let added = if rule == Rule::Fill {
                length
            } else {
                args.len()
            };
            state.grow(added.saturating_mul(16))?;
        }
        Rule::Keys => charge_keys(&state, &first, cx)?,
        Rule::Insert => state.grow(64)?,
        Rule::Sources => {
            for source in args.iter().skip(1) {
                charge_keys(&state, source, cx)?;
            }
        }
        Rule::Escape => {
            let text = first.to_string(cx)?;
            state.check_size(text.len().saturating_mul(9))?;
            new_first = Some(text.into());
        }
        Rule::Describe => {
            state.grow(64)?;
            if !first.is_undefined() {
                let text = first.to_string(cx)?;
                if text.len() > MAX_DESCRIPTION {
                    let error = JsNativeError::range().with_message("description is too long");
                    return Err(error.into());
                }
                new_first = Some(text.into());
            }
        }
        Rule::Create => {
            state.grow(64)?;
            check_chain(&state, &first, 100)?;
        }
        Rule::Relink => {
            check_chain(&state, args.get_or_undefined(1), MAX_RELINKED_CHAIN)?;
            let relinks = state.relinks.get();
            if relinks >= MAX_RELINKS {
                let error = JsNativeError::range().with_message("too many changed prototypes");
                return Err(error.into());
            }
            state.relinks.set(relinks + 1);
        }
    }
    if let Some(value) = new_first {
        match args.first_mut() {
            Some(first) => *first = value,
            None => args.push(value),
        }
    }
    let result = original.call(&this, &args, cx)?;
    drop(this);
    match rule {
        Rule::Cut => keep(&state, result, true),
        Rule::Name | Rule::Convert | Rule::Repeat | Rule::Pad | Rule::Escape => {
            keep(&state, result, false)
        }
        Rule::Edit => {
            if let Some(removed) = result.as_object().filter(JsObject::is_array) {
                state.grow(length_of(&removed, cx)?.saturating_mul(16))?;
            }
            Ok(result)
        }
        _ => Ok(result),
    }
}

/// Follows a string that one of the engine's functions made. A string that is a slice, or that
/// someone else already holds, is copied.
fn keep(state: &State, result: JsValue, is_slice: bool) -> JsResult<JsValue> {
    let Some(text) = result.as_string() else {
        return Ok(result);
    };
    drop(result);
    if is_slice || text.refcount() != Some(1) {
        return Ok(state.concat(&[text.as_str()])?.into());
    }
    state.track(&text)?;
    Ok(text.into())
}

/// Moves the constants of `Symbol` to its wrapper.
fn replace_symbol(allowed: &[(JsObject, &str)], cx: &mut Context) -> JsResult<()> {
    let wrapper = object_at("Symbol", cx)?;
    let prototype = object_at("Object.getPrototypeOf(Object(Symbol()))", cx)?;
    define(&prototype, "constructor", wrapper.clone(), cx)?;
    let position = ALLOWED.iter().position(|(path, _)| *path == "Symbol");
    let Some((original, names)) = position.and_then(|at| allowed.get(at)) else {
        return Err(broken("the engine has no symbols"));
    };
    for name in names.split_whitespace().chain(["prototype"]) {
        let value = original.get(JsString::from(name), cx)?;
        define(&wrapper, name, value, cx)?;
    }
    Ok(())
}

/// Puts a constructor of ours before one of the engine's.
fn replace_constructor(
    name: &str,
    length: usize,
    native: NativeFunction,
    cx: &mut Context,
) -> JsResult<()> {
    let prototype = object_at(&format!("{name}.prototype"), cx)?;
    let function = FunctionObjectBuilder::new(cx.realm(), native)
        .name(JsString::from(name))
        .length(length)
        .constructor(true)
        .build();
    define(&function, "prototype", prototype.clone(), cx)?;
    define(&prototype, "constructor", function.clone(), cx)?;
    define(&cx.global_object(), name, function, cx)
}

fn replace_regexp(natives: &JsObject, cx: &mut Context) -> JsResult<()> {
    let original = object_at("RegExp", cx)?;
    // Without `new` the first parameter is undefined, and the engine's constructor is used.
    let native = NativeFunction::from_copy_closure_with_captures(
        |new_target, args, original: &JsObject, cx| {
            let target = new_target.as_object();
            make_regexp(original, args, target.as_ref(), cx)
        },
        original.clone(),
    );
    replace_constructor("RegExp", 2, native, cx)?;
    let native = NativeFunction::from_copy_closure_with_captures(
        |_, args, original: &JsObject, cx| make_regexp(original, args, None, cx),
        original,
    );
    define(natives, "regExp", build(native, "regExp", 1, cx), cx)
}

fn make_regexp(
    original: &JsObject,
    args: &[JsValue],
    new_target: Option<&JsObject>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let _call = state.enter_native()?;
    let pattern = args.get_or_undefined(0);
    let given = args.get_or_undefined(1);
    let (source, old_flags) = if pattern.is_regexp() {
        regex_parts(&state, pattern, cx)?
    } else if pattern.is_undefined() {
        (JsString::default(), String::new())
    } else {
        (pattern.to_string(cx)?, String::new())
    };
    let flags = if given.is_undefined() {
        old_flags
    } else {
        given.to_string(cx)?.to_std_string_lossy()
    };
    state.program(&source, &flags)?;
    state.grow(source.len().saturating_mul(8).saturating_add(512))?;
    let args = [source.into(), JsString::from(flags.as_str()).into()];
    Ok(original.construct(&args, new_target, cx)?.into())
}

/// Names the helpers of `guard.rs` as constants, which no script can change.
fn define_helpers(state: &State, global: &JsObject, cx: &mut Context) -> JsResult<()> {
    let prefix = &state.prefix;
    let holder = format!("{prefix}helpers");
    let mut functions = Vec::new();
    let mut names = Vec::new();
    for (index, (letter, native)) in HELPERS.iter().enumerate() {
        functions.push(build(NativeFunction::from_fn_ptr(*native), "helper", 0, cx).into());
        names.push(format!("{prefix}{letter} = {holder}[{index}]"));
    }
    let functions = JsArray::from_iter(functions, cx);
    define(global, &holder, functions, cx)?;
    cx.eval(Source::from_bytes(&format!("const {};", names.join(", "))))?;
    global.delete_property_or_throw(JsString::from(holder.as_str()), cx)?;
    Ok(())
}

/// Puts the functions of the prelude where they belong.
fn install_prelude(state: &State, parts: &JsObject, cx: &mut Context) -> JsResult<()> {
    let mut fill = None;
    for key in parts.own_property_keys(cx)? {
        let PropertyKey::String(path) = &key else {
            continue;
        };
        let path = path.to_std_string_lossy();
        let methods = parts.get(key, cx)?.to_object(cx)?;
        match path.as_str() {
            "drain" => {
                if let Some(drain) = methods.get(js_string!("drain"), cx)?.as_object() {
                    // Set once, by this function.
                    let _ = state.drain.set(drain);
                }
            }
            "fill" => fill = Some(methods),
            _ => {
                let target = object_at(&path, cx)?;
                for name in methods.own_property_keys(cx)? {
                    let method = methods.get(name.clone(), cx)?;
                    target.define_property_or_throw(name, hidden(method), cx)?;
                }
            }
        }
    }
    let Some(fill) = fill else {
        return Err(broken("the prelude is incomplete"));
    };
    for (name, kind) in [
        ("Map", js_string!("map")),
        ("WeakMap", js_string!("map")),
        ("Set", js_string!("set")),
        ("WeakSet", js_string!("set")),
    ] {
        let original = object_at(name, cx)?;
        let Some(fill) = fill.get(kind, cx)?.as_object() else {
            return Err(broken("the prelude is incomplete"));
        };
        let native =
            NativeFunction::from_copy_closure_with_captures(make_collection, (original, fill));
        replace_constructor(name, 0, native, cx)?;
    }
    Ok(())
}

/// Makes a map or set. The engine makes it empty, and the prelude fills it.
fn make_collection(
    new_target: &JsValue,
    args: &[JsValue],
    parts: &(JsObject, JsObject),
    cx: &mut Context,
) -> JsResult<JsValue> {
    let (original, fill) = parts;
    State::of(cx)?.grow(128)?;
    let Some(new_target) = new_target.as_object() else {
        return Err(JsNativeError::typ().with_message("use 'new' here").into());
    };
    let made: JsValue = original.construct(&[], Some(&new_target), cx)?.into();
    let items = args.get_or_undefined(0);
    if !items.is_null_or_undefined() {
        fill.call(&JsValue::undefined(), &[made.clone(), items.clone()], cx)?;
    }
    Ok(made)
}

// ----- Replacements -----

fn array_join(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let list = this.to_object(cx)?;
    join(&list, args.get_or_undefined(0), cx)
}

fn join(list: &JsObject, separator: &JsValue, cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let _call = state.enter_native()?;
    let separator = if separator.is_undefined() {
        js_string!(",")
    } else {
        separator.to_string(cx)?
    };
    // The lists below take about this much for each item.
    state.check_size(length_of(list, cx)?.saturating_mul(64))?;
    let mut texts = Vec::new();
    for item in items_of(&state, list, cx)? {
        let is_empty = item.is_null_or_undefined();
        texts.push(if is_empty {
            JsString::default()
        } else {
            item.to_string(cx)?
        });
    }
    let mut parts: Vec<JsStr<'_>> = Vec::with_capacity(texts.len() * 2);
    for (index, text) in texts.iter().enumerate() {
        if index > 0 {
            parts.push(separator.as_str());
        }
        parts.push(text.as_str());
    }
    Ok(state.concat(&parts)?.into())
}

/// Reads an index that counts from the end if negative.
fn relative(value: &JsValue, missing: usize, length: usize, cx: &mut Context) -> JsResult<usize> {
    if value.is_undefined() {
        return Ok(missing);
    }
    let index = value.to_number(cx)?;
    // Converting a float to an integer saturates, and turns NaN into zero.
    Ok(if index < 0.0 {
        length.saturating_sub((-index) as usize)
    } else {
        (index as usize).min(length)
    })
}

fn array_slice(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let _call = state.enter_native()?;
    let list = this.to_object(cx)?;
    let length = length_of(&list, cx)?;
    let start = relative(args.get_or_undefined(0), 0, length, cx)?;
    let end = relative(args.get_or_undefined(1), length, length, cx)?;
    let count = end.saturating_sub(start);
    state.step(count / 8)?;
    state.grow(count.saturating_mul(16).saturating_add(64))?;
    let mut items = Vec::new();
    for index in start..end {
        items.push(list.get(index, cx)?);
    }
    Ok(JsArray::from_iter(items, cx).into())
}

fn callable(value: &JsValue) -> JsResult<JsObject> {
    value.as_callable().ok_or_else(|| {
        JsNativeError::typ()
            .with_message("a function is needed")
            .into()
    })
}

fn function_call(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let _call = state.enter_native()?;
    callable(this)?.call(
        args.get_or_undefined(0),
        args.get(1..).unwrap_or_default(),
        cx,
    )
}

fn function_apply(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let _call = state.enter_native()?;
    let function = callable(this)?;
    let list = args.get_or_undefined(1);
    let items = if list.is_null_or_undefined() {
        Vec::new()
    } else {
        let Some(list) = list.as_object() else {
            return Err(JsNativeError::typ()
                .with_message("the arguments must be a list")
                .into());
        };
        if length_of(&list, cx)? > MAX_ARGUMENTS {
            return Err(JsNativeError::range()
                .with_message("too many arguments")
                .into());
        }
        items_of(&state, &list, cx)?
    };
    function.call(args.get_or_undefined(0), &items, cx)
}

/// The engine would show the rewritten source.
fn function_text(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let _call = state.enter_native()?;
    let name = callable(this)?
        .get(js_string!("name"), cx)?
        .as_string()
        .unwrap_or_default();
    let (start, end) = (js_string!("function "), js_string!("() { [native code] }"));
    Ok(state
        .concat(&[start.as_str(), name.as_str(), end.as_str()])?
        .into())
}

fn math_random(_: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::new(State::of(cx)?.random()))
}

// ----- Natives for the prelude -----

fn native_call(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    function_call(
        args.get_or_undefined(0),
        args.get(1..).unwrap_or_default(),
        cx,
    )
}

fn native_apply(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    function_apply(
        args.get_or_undefined(0),
        args.get(1..).unwrap_or_default(),
        cx,
    )
}

fn message(args: &[JsValue]) -> String {
    args.get_or_undefined(0)
        .as_string()
        .unwrap_or_default()
        .to_std_string_lossy()
}

fn native_fail(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Err(JsNativeError::typ().with_message(message(args)).into())
}

fn native_fail_range(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Err(JsNativeError::range().with_message(message(args)).into())
}

fn native_length(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let list = args.get_or_undefined(0).to_object(cx)?;
    Ok(JsValue::new(length_of(&list, cx)?))
}

fn native_to_length(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::new(args.get_or_undefined(0).to_length(cx)?))
}

fn native_integer(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let number = args.get_or_undefined(0).to_number(cx)?;
    Ok(JsValue::new(if number.is_nan() {
        0.0
    } else {
        number.trunc()
    }))
}

fn native_object(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    Ok(args.get_or_undefined(0).to_object(cx)?.into())
}

fn native_items(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let list = args.get_or_undefined(0).to_object(cx)?;
    Ok(copy_items(&state, &list, cx)?.into())
}

fn native_text(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    Ok(args.get_or_undefined(0).to_string(cx)?.into())
}

fn native_self(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    Ok(receiver_text(args.get_or_undefined(0), cx)?.into())
}

fn native_is_iterable(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let value = args.get_or_undefined(0);
    let iterates = match value.as_object() {
        Some(object) => !object.get(JsSymbol::iterator(), cx)?.is_null_or_undefined(),
        None => value.is_string(),
    };
    Ok(JsValue::new(iterates))
}

fn native_is_regexp(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::new(args.get_or_undefined(0).is_regexp()))
}

/// Takes the value out of a `Number`, `String`, or `Boolean` object.
fn native_unbox(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let value = args.get_or_undefined(0);
    let Some(object) = value.as_object() else {
        return Ok(value.clone());
    };
    if let Some(number) = object.downcast_ref::<f64>() {
        return Ok(JsValue::new(*number));
    }
    if let Some(truth) = object.downcast_ref::<bool>() {
        return Ok(JsValue::new(*truth));
    }
    if let Some(text) = object.downcast_ref::<JsString>() {
        return Ok(JsValue::new((*text).clone()));
    }
    Ok(value.clone())
}

fn text_at(args: &[JsValue], index: usize, cx: &mut Context) -> JsResult<JsString> {
    args.get_or_undefined(index).to_string(cx)
}

fn number_at(args: &[JsValue], index: usize) -> usize {
    // Converting a float to an integer saturates.
    args.get_or_undefined(index).as_number().unwrap_or(0.0) as usize
}

fn native_cut(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let text = text_at(args, 0, cx)?;
    Ok(state
        .cut(&text, number_at(args, 1), number_at(args, 2))?
        .into())
}

fn native_join(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    array_join(
        args.get_or_undefined(0),
        args.get(1..).unwrap_or_default(),
        cx,
    )
}

/// Searches a text and charges for the distance.
fn search(
    state: &State,
    text: &JsString,
    wanted: &JsString,
    from: usize,
) -> JsResult<Option<usize>> {
    if from > text.len() {
        return Ok(None);
    }
    let found = text.index_of(wanted.as_str(), from);
    let distance = found.unwrap_or(text.len()).saturating_sub(from);
    state.step((distance / 256).saturating_mul(wanted.len() / 16 + 1))?;
    Ok(found)
}

fn native_find(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let (text, wanted) = (text_at(args, 0, cx)?, text_at(args, 1, cx)?);
    let found = search(&state, &text, &wanted, number_at(args, 2))?;
    Ok(found.map_or_else(|| JsValue::new(-1), JsValue::new))
}

fn native_split(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let text = text_at(args, 0, cx)?;
    let most = number_at(args, 2);
    let mut parts: Vec<JsValue> = Vec::new();
    if most == 0 {
        return Ok(JsArray::from_iter(parts, cx).into());
    }
    if args.get_or_undefined(1).is_undefined() {
        parts.push(text.into());
        return Ok(JsArray::from_iter(parts, cx).into());
    }
    let separator = text_at(args, 1, cx)?;
    let mut from = 0;
    if separator.is_empty() {
        while from < text.len().min(most) {
            state.step(1)?;
            parts.push(state.cut(&text, from, from + 1)?.into());
            from += 1;
        }
        return Ok(JsArray::from_iter(parts, cx).into());
    }
    while parts.len() < most {
        state.step(1)?;
        let Some(found) = search(&state, &text, &separator, from)? else {
            parts.push(state.cut(&text, from, text.len())?.into());
            break;
        };
        parts.push(state.cut(&text, from, found)?.into());
        from = found + separator.len();
    }
    Ok(JsArray::from_iter(parts, cx).into())
}

/// Whether two units starting at `at` form one character.
fn is_pair(text: &JsString, at: usize) -> bool {
    matches!(text.code_unit_at(at), Some(0xD800..=0xDBFF))
        && matches!(text.code_unit_at(at + 1), Some(0xDC00..=0xDFFF))
}

fn native_char_length(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let text = text_at(args, 0, cx)?;
    Ok(JsValue::new(
        1 + i32::from(is_pair(&text, number_at(args, 1))),
    ))
}

/// The pattern and the flags of a regular expression, whatever a script did to its prototype.
fn regex_parts(state: &State, regex: &JsValue, cx: &mut Context) -> JsResult<(JsString, String)> {
    let mut source = JsString::default();
    let mut flags = String::new();
    for (getter, (_, letter)) in state
        .regex_getters
        .get()
        .into_iter()
        .flatten()
        .zip(REGEX_PARTS)
    {
        let value = getter.call(regex, &[], cx)?;
        if let Some(text) = value.as_string() {
            source = text;
        } else if value.to_boolean() {
            flags.push(*letter);
        }
    }
    Ok((source, flags))
}

fn native_flags(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let (_, flags) = regex_parts(&state, args.get_or_undefined(0), cx)?;
    // The bits have names in `prelude.js`.
    let bit = |letter: char, value: i32| if flags.contains(letter) { value } else { 0 };
    Ok(JsValue::new(bit('g', 1) | bit('y', 2) | bit('u', 4)))
}

fn native_exec(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let (source, flags) = regex_parts(&state, args.get_or_undefined(0), cx)?;
    let program = state.program(&source, &flags)?;
    let text = text_at(args, 1, cx)?;
    let units = match text.variant() {
        boa_engine::string::JsStrVariant::Latin1(units) => Text::Latin1(units),
        boa_engine::string::JsStrVariant::Utf16(units) => Text::Utf16(units),
    };
    let found = program.find(units, number_at(args, 2), &mut Matching(&state))?;
    match found {
        Some(captures) => match_result(&state, &program, &captures, &text, flags.contains('d'), cx),
        None => Ok(JsValue::null()),
    }
}

/// Builds the array that `exec` returns.
fn match_result(
    state: &State,
    program: &Program,
    captures: &Captures,
    text: &JsString,
    has_indices: bool,
    cx: &mut Context,
) -> JsResult<JsValue> {
    state.grow(captures.len() * 32 + 128)?;
    let mut texts = Vec::with_capacity(captures.len());
    let mut places = Vec::new();
    for capture in captures {
        texts.push(match capture {
            Some((start, end)) => state.cut(text, *start, *end)?.into(),
            None => JsValue::undefined(),
        });
        if has_indices {
            places.push(match capture {
                Some((start, end)) => {
                    JsArray::from_iter([JsValue::new(*start), JsValue::new(*end)], cx).into()
                }
                None => JsValue::undefined(),
            });
        }
    }
    let start = captures
        .first()
        .copied()
        .flatten()
        .map_or(0, |(start, _)| start);
    let named = |values: &[JsValue], cx: &mut Context| -> JsResult<JsValue> {
        if program.names.is_empty() {
            return Ok(JsValue::undefined());
        }
        let groups = JsObject::with_null_proto();
        for (name, group) in &program.names {
            let value = values.get(*group).cloned().unwrap_or_default();
            groups.create_data_property_or_throw(JsString::from(name.as_str()), value, cx)?;
        }
        Ok(groups.into())
    };
    let groups = named(&texts, cx)?;
    let result = JsArray::from_iter(texts, cx);
    result.create_data_property_or_throw(js_string!("index"), start, cx)?;
    result.create_data_property_or_throw(js_string!("input"), text.clone(), cx)?;
    result.create_data_property_or_throw(js_string!("groups"), groups, cx)?;
    if has_indices {
        let groups = named(&places, cx)?;
        let indices = JsArray::from_iter(places, cx);
        indices.create_data_property_or_throw(js_string!("groups"), groups, cx)?;
        result.create_data_property_or_throw(js_string!("indices"), indices, cx)?;
    }
    Ok(result.into())
}

/// Fills in `$1`, `$&`, and the like in a replacement.
fn native_expand(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let template = text_at(args, 0, cx)?;
    if !template.contains(b'$') {
        return Ok(template.into());
    }
    let text = text_at(args, 1, cx)?;
    let found = args.get_or_undefined(2).to_object(cx)?;
    let captures = items_of(&state, &found, cx)?;
    let whole = captures
        .first()
        .cloned()
        .unwrap_or_default()
        .to_string(cx)?;
    let start = found
        .get(js_string!("index"), cx)?
        .as_number()
        .unwrap_or(0.0) as usize;
    let groups = found.get(js_string!("groups"), cx)?;
    state.step(template.len() / 16)?;

    let unit = |at: usize| {
        template
            .code_unit_at(at)
            .and_then(|unit| u8::try_from(unit).ok())
    };
    let digit = |at: usize| {
        unit(at)
            .filter(u8::is_ascii_digit)
            .map(|d| usize::from(d - b'0'))
    };
    let mut parts: Vec<JsString> = Vec::new();
    let mut plain = 0;
    let mut may_close = true;
    let mut at = 0;
    while at < template.len() {
        if unit(at) != Some(b'$') {
            at += 1;
            continue;
        }
        let (value, length) = match unit(at + 1) {
            Some(b'$') => (js_string!("$"), 2),
            Some(b'&') => (whole.clone(), 2),
            Some(b'`') => (state.cut(&text, 0, start)?, 2),
            Some(b'\'') => (
                state.cut(&text, start.saturating_add(whole.len()), text.len())?,
                2,
            ),
            Some(b'<') if groups.is_object() && may_close => {
                let end = (at + 2..template.len()).find(|&end| unit(end) == Some(b'>'));
                let Some(end) = end else {
                    may_close = false;
                    at += 1;
                    continue;
                };
                let name = state.cut(&template, at + 2, end)?;
                let value = groups.to_object(cx)?.get(name, cx)?;
                (
                    if value.is_undefined() {
                        JsString::default()
                    } else {
                        value.to_string(cx)?
                    },
                    end + 1 - at,
                )
            }
            _ => {
                let one = digit(at + 1);
                let two = one.zip(digit(at + 2)).map(|(a, b)| a * 10 + b);
                let exists = |n: &usize| (1..captures.len()).contains(n);
                let group = two
                    .filter(exists)
                    .map(|n| (n, 3))
                    .or(one.filter(exists).map(|n| (n, 2)));
                let Some((group, length)) = group else {
                    at += 1;
                    continue;
                };
                let value = captures.get(group).cloned().unwrap_or_default();
                (
                    if value.is_undefined() {
                        JsString::default()
                    } else {
                        value.to_string(cx)?
                    },
                    length,
                )
            }
        };
        if plain < at {
            parts.push(state.cut(&template, plain, at)?);
        }
        parts.push(value);
        at += length;
        plain = at;
    }
    parts.push(state.cut(&template, plain, template.len())?);
    let parts: Vec<JsStr<'_>> = parts.iter().map(JsString::as_str).collect();
    Ok(state.concat(&parts)?.into())
}

/// Writes a text as a JSON string.
fn native_quote(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let text = text_at(args, 0, cx)?;
    state.check_size(text.len().saturating_mul(12))?;
    let mut out: Vec<u16> = Vec::with_capacity(text.len() + 2);
    out.push(u16::from(b'"'));
    let mut after_high = false;
    for (at, unit) in text.iter().enumerate() {
        let is_pair_start = is_pair(&text, at);
        let escape = match unit {
            0x08 => Some(b'b'),
            0x09 => Some(b't'),
            0x0A => Some(b'n'),
            0x0C => Some(b'f'),
            0x0D => Some(b'r'),
            0x22 => Some(b'"'),
            0x5C => Some(b'\\'),
            _ => None,
        };
        let is_lone = (0xD800..0xE000).contains(&unit) && !is_pair_start && !after_high;
        if let Some(letter) = escape {
            out.extend([u16::from(b'\\'), u16::from(letter)]);
        } else if unit < 0x20 || is_lone {
            out.extend(format!("\\u{unit:04x}").encode_utf16());
        } else {
            out.push(unit);
        }
        after_high = is_pair_start;
    }
    out.push(u16::from(b'"'));
    if text.as_str().is_latin1() {
        let bytes: Vec<u8> = out.iter().map(|unit| unit.to_le_bytes()[0]).collect();
        return Ok(state.concat(&[JsStr::latin1(&bytes)])?.into());
    }
    Ok(state.concat(&[JsStr::utf16(&out)])?.into())
}

/// Runs the engine's `JSON.parse` on text that is not nested too deeply for it.
fn json_parse(
    _: &JsValue,
    args: &[JsValue],
    original: &JsObject,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    let text = text_at(args, 0, cx)?;
    // The engine builds a syntax tree, and then the values.
    state.grow(text.len().saturating_mul(32).saturating_add(256))?;
    state.step(text.len() / 16)?;
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut is_escaped = false;
    for unit in text.iter() {
        let c = u8::try_from(unit).unwrap_or(b' ');
        if in_string {
            in_string = is_escaped || c != b'"';
            is_escaped = !is_escaped && c == b'\\';
            continue;
        }
        match c {
            b'"' => in_string = true,
            b'[' | b'{' => depth += 1,
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth > MAX_JSON_DEPTH {
            return Err(JsNativeError::range()
                .with_message("JSON is nested too deeply")
                .into());
        }
    }
    original.call(&JsValue::undefined(), &[text.into()], cx)
}
