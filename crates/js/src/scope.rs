//! Access to a running engine, for the application and for host functions.

use std::any::{Any, TypeId};
use std::fmt;
use std::path::Path;
use std::rc::Rc;

use boa_engine::error::{EngineError, RuntimeLimitError};
use boa_engine::object::FunctionObjectBuilder;
use boa_engine::object::builtins::{JsDate, JsFunction};
use boa_engine::property::PropertyKey;
use boa_engine::{
    Context, JsError, JsNativeError, JsNativeErrorKind, JsObject, JsResult, JsString, JsValue,
    NativeFunction, Script, Source, js_string,
};

use crate::error::ScriptError;
use crate::guard;
use crate::host::ScriptHost;
use crate::meter::{Slot, State, Stop};
use crate::value::{Object, Value};

/// A Rust function that scripts can call: the receiver, the arguments, and access to the engine.
pub(crate) type HostFunction =
    Rc<dyn Fn(&mut Scope<'_>, &JsValue, &[Value]) -> Result<Value, ScriptError>>;

/// Characters of an error message that are kept.
const MAX_MESSAGE: usize = 4096;
/// Stack values the engine may use. Its own default is too low for a long argument list.
pub(crate) const MAX_STACK: usize = 1 << 20;

/// Access to the engine while it runs.
///
/// [`Runtime::enter`](crate::Runtime::enter) gives one to the application, and every host function
/// receives one. All work done through it shares the limits of that one entry.
pub struct Scope<'a> {
    pub(crate) cx: &'a mut Context,
    pub(crate) state: Rc<State>,
}

impl fmt::Debug for Scope<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scope").finish_non_exhaustive()
    }
}

impl Scope<'_> {
    /// Runs a script and returns the value of its last statement. `name` appears in errors.
    ///
    /// # Errors
    ///
    /// Fails if the text is not a valid script, if it throws, or if it reaches a limit.
    pub fn evaluate(&mut self, name: &str, source: &str) -> Result<Value, ScriptError> {
        let checked = self.compile(name, source)?;
        let value = checked
            .evaluate(self.cx)
            .and_then(|value| self.read(&value));
        value.map_err(|error| self.failure(error, name))
    }

    fn compile(&mut self, name: &str, source: &str) -> Result<Script, ScriptError> {
        let text = match rewrite(&self.state, source) {
            Ok(text) => text,
            Err(Refusal::Guard(error)) => {
                let before = source.get(..error.offset).unwrap_or(source);
                let line_start = before.rfind('\n').map_or(0, |at| at + 1);
                let column = before.get(line_start..).unwrap_or_default().chars().count() + 1;
                let line = before.matches('\n').count() + 1;
                return Err(ScriptError::Syntax {
                    script: name.to_owned(),
                    line: u32::try_from(line).unwrap_or(0),
                    column: u32::try_from(column).unwrap_or(0),
                    message: error.message,
                });
            }
            Err(Refusal::Limit(error)) => return Err(self.failure(error, name)),
        };
        let source = Source::from_bytes(&text).with_path(Path::new(name));
        Script::parse(source, None, self.cx).map_err(|error| match self.failure(error, name) {
            ScriptError::Thrown { message, .. } => syntax_error(name, &message),
            other => other,
        })
    }

    /// Calls a function with a receiver, which is `this` inside it.
    ///
    /// # Errors
    ///
    /// Fails if the object is not a function, if it throws, or if it reaches a limit.
    pub fn call(
        &mut self,
        function: &Object,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        self.attempt(|scope| {
            let state = scope.state.clone();
            let _call = state.enter_native()?;
            let this = this.to_js(&state, scope.cx)?;
            let arguments: Vec<JsValue> = arguments
                .iter()
                .map(|argument| argument.to_js(&state, scope.cx))
                .collect::<JsResult<_>>()?;
            let result = function.0.call(&this, &arguments, scope.cx)?;
            scope.read(&result)
        })
    }

    /// Charges bytes that a host function is about to use against the memory of the script.
    ///
    /// # Errors
    ///
    /// Fails if the script reaches its limit.
    pub fn charge(&mut self, bytes: usize) -> Result<(), ScriptError> {
        self.attempt(|scope| scope.state.grow(bytes))
    }

    /// The global object.
    #[must_use]
    pub fn global(&self) -> Object {
        Object(self.cx.global_object())
    }

    /// Reads a property.
    ///
    /// # Errors
    ///
    /// Fails if a getter throws, or if the script reaches a limit.
    pub fn get(&mut self, object: &Object, name: &str) -> Result<Value, ScriptError> {
        self.attempt(|scope| {
            let value = object.0.get(JsString::from(name), scope.cx)?;
            scope.read(&value)
        })
    }

    /// Writes a property.
    ///
    /// # Errors
    ///
    /// Fails if the property is read-only, if a setter throws, or if the script reaches a limit.
    pub fn set(&mut self, object: &Object, name: &str, value: &Value) -> Result<(), ScriptError> {
        self.attempt(|scope| {
            scope.state.grow(64)?;
            let value = value.to_js(&scope.state, scope.cx)?;
            object.0.set(JsString::from(name), value, true, scope.cx)?;
            Ok(())
        })
    }

    /// The names of an object's own properties. Symbols are left out.
    ///
    /// # Errors
    ///
    /// Fails if the script reaches a limit.
    pub fn keys(&mut self, object: &Object) -> Result<Vec<String>, ScriptError> {
        self.attempt(|scope| {
            let keys = object.0.own_property_keys(scope.cx)?;
            scope.state.grow(keys.len().saturating_mul(64))?;
            let names = keys.iter().filter_map(|key| match key {
                PropertyKey::String(name) => Some(name.to_std_string_lossy()),
                PropertyKey::Index(index) => Some(index.get().to_string()),
                PropertyKey::Symbol(_) => None,
            });
            Ok(names.collect())
        })
    }

    /// Makes an empty object.
    ///
    /// # Errors
    ///
    /// Fails if the script reaches a limit.
    pub fn object(&mut self) -> Result<Object, ScriptError> {
        self.attempt(|scope| {
            scope.state.grow(64)?;
            Ok(Object(JsObject::with_object_proto(scope.cx.intrinsics())))
        })
    }

    /// Makes a function that runs a Rust closure. An error it returns is thrown in the script.
    ///
    /// # Errors
    ///
    /// Fails if the script reaches a limit.
    pub fn function(
        &mut self,
        name: &str,
        arity: usize,
        function: impl Fn(&mut Scope<'_>, &[Value]) -> Result<Value, ScriptError> + 'static,
    ) -> Result<Object, ScriptError> {
        let function: HostFunction = Rc::new(
            move |scope: &mut Scope<'_>, _: &JsValue, arguments: &[Value]| {
                function(scope, arguments)
            },
        );
        self.attempt(|scope| {
            Ok(Object(
                make_function(&scope.state, scope.cx, name, arity, function)?.into(),
            ))
        })
    }

    /// Makes a `Date` from milliseconds since 1970 in UTC.
    ///
    /// # Errors
    ///
    /// Fails if the script reaches a limit.
    pub fn date(&mut self, milliseconds: f64) -> Result<Object, ScriptError> {
        self.attempt(|scope| {
            scope.state.grow(64)?;
            let date = JsDate::new(scope.cx);
            date.set_time(milliseconds, scope.cx)?;
            Ok(Object(date.into()))
        })
    }

    /// The milliseconds of a `Date`, or `None` for another object. An invalid date gives NaN.
    #[must_use]
    pub fn date_value(&mut self, object: &Object) -> Option<f64> {
        let date = JsDate::from_object(object.0.clone()).ok()?;
        date.get_time(self.cx).ok()?.as_number()
    }

    /// Whether the object can be called.
    #[must_use]
    pub fn is_function(&self, object: &Object) -> bool {
        object.0.is_callable()
    }

    /// Converts a value to text as a script would.
    ///
    /// # Errors
    ///
    /// Fails if a conversion written in the script throws or reaches a limit.
    pub fn to_text(&mut self, value: &Value) -> Result<String, ScriptError> {
        if let Value::String(text) = value {
            return Ok(text.clone());
        }
        self.attempt(|scope| {
            let state = scope.state.clone();
            let _call = state.enter_native()?;
            let text = value.to_js(&state, scope.cx)?.to_string(scope.cx)?;
            state.check_size(text.len().saturating_mul(3))?;
            Ok(text.to_std_string_lossy())
        })
    }

    /// Converts a value to a number as a script would, which may give NaN.
    ///
    /// # Errors
    ///
    /// Fails if a conversion written in the script throws or reaches a limit.
    pub fn to_number(&mut self, value: &Value) -> Result<f64, ScriptError> {
        if let Value::Number(number) = value {
            return Ok(*number);
        }
        self.attempt(|scope| {
            let state = scope.state.clone();
            let _call = state.enter_native()?;
            value.to_js(&state, scope.cx)?.to_number(scope.cx)
        })
    }

    /// Makes a script object for a value whose class is registered.
    ///
    /// Each call makes a new object. Keep the result where scripts must see the same one again.
    ///
    /// # Errors
    ///
    /// Fails if the class of `T` is not registered, or if the script reaches a limit.
    pub fn create<T: 'static>(&mut self, value: T) -> Result<Object, ScriptError> {
        let prototype = self.state.classes.borrow().get(&TypeId::of::<T>()).cloned();
        let Some(prototype) = prototype else {
            return Err(ScriptError::type_error(
                "the class of this object is not registered",
            ));
        };
        self.attempt(|scope| {
            let token = scope.state.insert(Slot::Object(Rc::new(value)))?;
            Ok(Object(JsObject::from_proto_and_data(prototype, token)))
        })
    }

    /// The Rust value behind a script object, if it is a `T`.
    #[must_use]
    pub fn host_value<T: 'static>(&self, object: &Object) -> Option<Rc<T>> {
        let value = if object.0 == self.cx.global_object() {
            self.state.global.borrow().clone()?
        } else {
            let token: Rc<str> = object.0.downcast_ref::<Rc<str>>()?.clone();
            match self.state.slot(&token)? {
                Slot::Object(value) => value,
                Slot::Function(_) => return None,
            }
        };
        value.downcast().ok()
    }

    /// The application's services.
    #[must_use]
    pub fn host(&self) -> &dyn ScriptHost {
        &*self.state.host
    }

    /// The Rust value a method was called on.
    pub(crate) fn receiver<T: 'static>(&self, this: &JsValue) -> Result<Rc<T>, ScriptError> {
        // A bare call such as `getField("a")` has no receiver and means the global object.
        let object = this.as_object().unwrap_or_else(|| self.cx.global_object());
        self.host_value(&Object(object))
            .ok_or_else(|| ScriptError::type_error("this function belongs to another object"))
    }

    fn read(&mut self, value: &JsValue) -> JsResult<Value> {
        Value::from_js(value, &self.state, self.cx)
    }

    /// Runs engine calls and turns their error into ours.
    pub(crate) fn attempt<T>(
        &mut self,
        run: impl FnOnce(&mut Scope<'_>) -> JsResult<T>,
    ) -> Result<T, ScriptError> {
        run(self).map_err(|error| self.failure(error, ""))
    }

    /// Describes an engine error. `script` is the name to look for when finding the line.
    pub(crate) fn failure(&mut self, error: JsError, script: &str) -> ScriptError {
        match self.state.stopped() {
            Some(Stop::Steps) => return ScriptError::StepLimit,
            Some(Stop::Memory) => return ScriptError::MemoryLimit,
            Some(Stop::Depth) => return ScriptError::DepthLimit,
            Some(Stop::Cancelled) => return ScriptError::Cancelled,
            None => {}
        }
        if let Some(engine) = error.as_engine() {
            return match engine {
                EngineError::RuntimeLimit(RuntimeLimitError::LoopIteration) => {
                    ScriptError::StepLimit
                }
                EngineError::RuntimeLimit(_) => ScriptError::DepthLimit,
                other => ScriptError::Engine(other.to_string()),
            };
        }
        if let Some(native) = error.as_native() {
            let name = kind_name(native.kind());
            let message = native.message().chars().take(MAX_MESSAGE).collect();
            return ScriptError::Thrown {
                name: name.to_owned(),
                message,
                line: line_in(&error.to_string(), script),
            };
        }
        let value = error.as_opaque().cloned().unwrap_or_default();
        let Some(object) = value.as_object() else {
            let message = value
                .to_string(self.cx)
                .map(|text| short(&text))
                .unwrap_or_default();
            return ScriptError::thrown("", message);
        };
        let mut part = |name: JsString| {
            let text = object
                .get(name, self.cx)
                .ok()
                .and_then(|value| value.as_string());
            text.map(|text| short(&text))
        };
        let name = part(js_string!("name")).unwrap_or_default();
        let message = part(js_string!("message")).unwrap_or_else(|| "an object".to_owned());
        ScriptError::thrown(name, message)
    }

    /// Turns our error into one that a script can catch, unless it is a limit.
    pub(crate) fn exception(&mut self, error: ScriptError) -> JsError {
        let (name, message) = match error {
            ScriptError::StepLimit => return self.state.halt(Stop::Steps),
            ScriptError::MemoryLimit => return self.state.halt(Stop::Memory),
            ScriptError::DepthLimit => return self.state.halt(Stop::Depth),
            ScriptError::Cancelled => return self.state.halt(Stop::Cancelled),
            ScriptError::Thrown { name, message, .. } => (name, message),
            ScriptError::Syntax { .. } => ("SyntaxError".to_owned(), error.to_string()),
            ScriptError::Engine(message) => ("Error".to_owned(), message),
        };
        let native = match name.as_str() {
            "TypeError" => JsNativeError::typ(),
            "RangeError" => JsNativeError::range(),
            "ReferenceError" => JsNativeError::reference(),
            "SyntaxError" => JsNativeError::syntax(),
            _ => JsNativeError::error(),
        };
        let native = native.with_message(message);
        if name != "Error" && matches!(native.kind(), JsNativeErrorKind::Error) {
            let error: JsError = native.into();
            let value = match error.into_opaque(self.cx) {
                Ok(value) => value,
                Err(error) => return error,
            };
            if let Some(object) = value.as_object() {
                let named = object.set(js_string!("name"), JsString::from(name), true, self.cx);
                return named
                    .err()
                    .unwrap_or_else(|| JsError::from_opaque(object.into()));
            }
            return JsError::from_opaque(value);
        }
        native.into()
    }
}

/// Why a text was not rewritten.
pub(crate) enum Refusal {
    Guard(guard::GuardError),
    Limit(JsError),
}

/// Rewrites a script, after charging for the engine's tree of it.
pub(crate) fn rewrite(state: &State, source: &str) -> Result<String, Refusal> {
    let size = source.len().saturating_mul(32).saturating_add(1024);
    state
        .grow(size)
        .and_then(|()| state.step(source.len() / 16))
        .map_err(Refusal::Limit)?;
    guard::rewrite(source, &state.prefix, state.limits.max_depth).map_err(Refusal::Guard)
}

/// Splits ` at line 3, col 5` off a message of the engine's parser. The column is that of the
/// rewritten text, so it is dropped.
fn syntax_error(script: &str, message: &str) -> ScriptError {
    let (text, line) = match message.rsplit_once(" at line ") {
        Some((text, position)) => (text, leading_number(position).unwrap_or(0)),
        None => (message, 0),
    };
    ScriptError::Syntax {
        script: script.to_owned(),
        line,
        column: 0,
        message: text.to_owned(),
    }
}

fn leading_number(text: &str) -> Option<u32> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text.get(..end)?.parse().ok()
}

/// Finds the innermost position in `script` in the engine's list of calls.
fn line_in(trace: &str, script: &str) -> Option<u32> {
    if script.is_empty() {
        return None;
    }
    let start = format!("({script}:");
    let mut calls = trace.lines().filter(|line| line.starts_with("    at "));
    calls.find_map(|line| leading_number(line.split_once(&start)?.1))
}

fn short(text: &JsString) -> String {
    text.as_str()
        .get(..text.len().min(MAX_MESSAGE))
        .map_or_else(String::new, |text| text.to_std_string_lossy())
}

fn kind_name(kind: &JsNativeErrorKind) -> &'static str {
    match kind {
        JsNativeErrorKind::Eval => "EvalError",
        JsNativeErrorKind::Range => "RangeError",
        JsNativeErrorKind::Reference => "ReferenceError",
        JsNativeErrorKind::Syntax => "SyntaxError",
        JsNativeErrorKind::Type => "TypeError",
        JsNativeErrorKind::Uri => "URIError",
        _ => "Error",
    }
}

/// Makes a script function for a host function.
pub(crate) fn make_function(
    state: &State,
    cx: &mut Context,
    name: &str,
    arity: usize,
    function: HostFunction,
) -> JsResult<JsFunction> {
    let token = state.insert(Slot::Function(function))?;
    let native = NativeFunction::from_copy_closure_with_captures(
        |this, arguments, token: &Rc<str>, cx| run_host(this, arguments, token, cx),
        token,
    );
    Ok(FunctionObjectBuilder::new(cx.realm(), native)
        .name(JsString::from(name))
        .length(arity)
        .build())
}

/// Runs a host function for a script.
pub(crate) fn run_host(
    this: &JsValue,
    arguments: &[JsValue],
    token: &Rc<str>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let state = State::of(cx)?;
    state.step(1)?;
    let _call = state.enter_native()?;
    let Some(Slot::Function(function)) = state.slot(token) else {
        return Err(JsNativeError::typ()
            .with_message("this function is gone")
            .into());
    };
    let arguments: Vec<Value> = arguments
        .iter()
        .map(|argument| Value::from_js(argument, &state, cx))
        .collect::<JsResult<_>>()?;
    let mut scope = Scope {
        cx,
        state: state.clone(),
    };
    match function(&mut scope, this, &arguments) {
        Ok(value) => value.to_js(&state, scope.cx),
        Err(error) => Err(scope.exception(error)),
    }
}

/// Stores the global host value.
pub(crate) fn set_global_value(state: &State, value: Rc<dyn Any>) {
    state.global.replace(Some(value));
}
