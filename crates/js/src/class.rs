//! Classes of host objects.

use std::any::TypeId;
use std::fmt;
use std::rc::Rc;

use boa_engine::object::FunctionObjectBuilder;
use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string};

use crate::error::ScriptError;
use crate::meter::Slot;
use crate::scope::{self, HostFunction, Scope};
use crate::value::Value;

/// Describes how scripts see a Rust type.
///
/// The methods and properties receive the value by shared reference, because a script may call one
/// method from inside another. Use `Cell` or `RefCell` for what changes. One class cannot extend
/// another.
///
/// # Examples
///
/// ```
/// use std::cell::Cell;
/// use rupdf_js::{Class, RefusingHost, Runtime, ScriptError, Value};
/// use rupdf_core::Limits;
///
/// struct Counter(Cell<f64>);
///
/// # fn run() -> Result<(), ScriptError> {
/// let class = Class::<Counter>::new("Counter")
///     .constructor(0, |_, _| Ok(Counter(Cell::new(0.0))))
///     .property("count", |counter, _| Ok(counter.0.get().into()))
///     .method("add", 1, |counter, scope, arguments| {
///         let step = scope.to_number(arguments.first().unwrap_or(&Value::Number(1.0)))?;
///         counter.0.set(counter.0.get() + step);
///         Ok(Value::Undefined)
///     });
/// let mut runtime = Runtime::new(&Limits::default(), RefusingHost)?;
/// runtime.register(&class)?;
/// let count = runtime.evaluate("example", "let c = new Counter(); c.add(2); c.add(3); c.count")?;
/// assert_eq!(count, Value::Number(5.0));
/// # Ok(())
/// # }
/// # fn main() -> Result<(), ScriptError> {
/// #     std::thread::Builder::new()
/// #         .stack_size(8 * 1024 * 1024)
/// #         .spawn(run)
/// #         .expect("spawn thread")
/// #         .join()
/// #         .expect("join thread")
/// # }
/// ```
pub struct Class<T> {
    name: String,
    members: Vec<Member>,
    constructor: Option<Constructor<T>>,
}

type ConstructorFn<T> = Rc<dyn Fn(&mut Scope<'_>, &[Value]) -> Result<T, ScriptError>>;

struct Constructor<T> {
    arity: usize,
    make: ConstructorFn<T>,
}

struct Member {
    name: String,
    kind: MemberKind,
}

enum MemberKind {
    Method {
        arity: usize,
        call: HostFunction,
    },
    Property {
        get: HostFunction,
        set: Option<HostFunction>,
    },
}

impl<T> fmt::Debug for Class<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let members: Vec<&str> = self
            .members
            .iter()
            .map(|member| member.name.as_str())
            .collect();
        f.debug_struct("Class")
            .field("name", &self.name)
            .field("members", &members)
            .field("has_constructor", &self.constructor.is_some())
            .finish()
    }
}

impl<T: 'static> Class<T> {
    /// Starts a class without members.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            members: Vec::new(),
            constructor: None,
        }
    }

    /// Lets scripts make objects with `new`. Without this, only Rust makes them.
    #[must_use]
    pub fn constructor(
        mut self,
        arity: usize,
        make: impl Fn(&mut Scope<'_>, &[Value]) -> Result<T, ScriptError> + 'static,
    ) -> Self {
        self.constructor = Some(Constructor {
            arity,
            make: Rc::new(make),
        });
        self
    }

    /// Adds a method. `arity` is the number of arguments it expects; it may receive fewer or more.
    #[must_use]
    pub fn method(
        mut self,
        name: impl Into<String>,
        arity: usize,
        call: impl Fn(&T, &mut Scope<'_>, &[Value]) -> Result<Value, ScriptError> + 'static,
    ) -> Self {
        let call: HostFunction = Rc::new(
            move |scope: &mut Scope<'_>, this: &JsValue, arguments: &[Value]| {
                let receiver = scope.receiver::<T>(this)?;
                call(&receiver, scope, arguments)
            },
        );
        self.members.push(Member {
            name: name.into(),
            kind: MemberKind::Method { arity, call },
        });
        self
    }

    /// Adds a property that scripts can only read.
    #[must_use]
    pub fn property(
        mut self,
        name: impl Into<String>,
        get: impl Fn(&T, &mut Scope<'_>) -> Result<Value, ScriptError> + 'static,
    ) -> Self {
        let kind = MemberKind::Property {
            get: getter(get),
            set: None,
        };
        self.members.push(Member {
            name: name.into(),
            kind,
        });
        self
    }

    /// Adds a property that scripts can read and change.
    #[must_use]
    pub fn writable(
        mut self,
        name: impl Into<String>,
        get: impl Fn(&T, &mut Scope<'_>) -> Result<Value, ScriptError> + 'static,
        set: impl Fn(&T, &mut Scope<'_>, &Value) -> Result<(), ScriptError> + 'static,
    ) -> Self {
        let set: HostFunction = Rc::new(
            move |scope: &mut Scope<'_>, this: &JsValue, arguments: &[Value]| {
                let receiver = scope.receiver::<T>(this)?;
                set(
                    &receiver,
                    scope,
                    arguments.first().unwrap_or(&Value::Undefined),
                )?;
                Ok(Value::Undefined)
            },
        );
        let kind = MemberKind::Property {
            get: getter(get),
            set: Some(set),
        };
        self.members.push(Member {
            name: name.into(),
            kind,
        });
        self
    }

    /// Makes the prototype, and the constructor if there is one.
    pub(crate) fn install(&self, scope: &mut Scope<'_>) -> JsResult<()> {
        let prototype = JsObject::with_object_proto(scope.cx.intrinsics());
        self.define_members(scope, &prototype)?;
        prototype.define_property_or_throw(
            boa_engine::JsSymbol::to_string_tag(),
            hidden(scope.state.text(&self.name)?.into()),
            scope.cx,
        )?;
        scope
            .state
            .classes
            .borrow_mut()
            .insert(TypeId::of::<T>(), prototype.clone());
        let Some(constructor) = &self.constructor else {
            return Ok(());
        };
        let make = constructor.make.clone();
        let construct: HostFunction = Rc::new(
            move |scope: &mut Scope<'_>, _: &JsValue, arguments: &[Value]| {
                let value = make(scope, arguments)?;
                scope.create(value).map(Value::Object)
            },
        );
        let token = scope.state.insert(Slot::Function(construct))?;
        let native = NativeFunction::from_copy_closure_with_captures(
            |new_target, arguments, token: &Rc<str>, cx| {
                if new_target.is_undefined() {
                    return Err(JsNativeError::typ().with_message("use 'new' here").into());
                }
                scope::run_host(new_target, arguments, token, cx)
            },
            token,
        );
        let function = FunctionObjectBuilder::new(scope.cx.realm(), native)
            .name(JsString::from(self.name.as_str()))
            .length(constructor.arity)
            .constructor(true)
            .build();
        prototype.define_property_or_throw(
            js_string!("constructor"),
            hidden(function.clone().into()),
            scope.cx,
        )?;
        function.define_property_or_throw(
            js_string!("prototype"),
            hidden(prototype.into()),
            scope.cx,
        )?;
        scope.cx.register_global_property(
            JsString::from(self.name.as_str()),
            function,
            Attribute::WRITABLE | Attribute::CONFIGURABLE,
        )
    }

    /// Defines the methods and properties on an object.
    pub(crate) fn define_members(&self, scope: &mut Scope<'_>, target: &JsObject) -> JsResult<()> {
        for member in &self.members {
            let mut make = |name: &str, arity: usize, function: &HostFunction| {
                scope::make_function(&scope.state, scope.cx, name, arity, function.clone())
                    .map(JsValue::from)
            };
            let descriptor = match &member.kind {
                MemberKind::Method { arity, call } => hidden(make(&member.name, *arity, call)?),
                MemberKind::Property { get, set } => {
                    let get = make(&member.name, 0, get)?;
                    let set = match set {
                        Some(set) => make(&member.name, 1, set)?,
                        None => JsValue::undefined(),
                    };
                    PropertyDescriptor::builder()
                        .get(get)
                        .set(set)
                        .enumerable(true)
                        .configurable(true)
                        .build()
                }
            };
            target.define_property_or_throw(
                JsString::from(member.name.as_str()),
                descriptor,
                scope.cx,
            )?;
        }
        Ok(())
    }
}

fn getter<T: 'static>(
    get: impl Fn(&T, &mut Scope<'_>) -> Result<Value, ScriptError> + 'static,
) -> HostFunction {
    Rc::new(move |scope: &mut Scope<'_>, this: &JsValue, _: &[Value]| {
        let receiver = scope.receiver::<T>(this)?;
        get(&receiver, scope)
    })
}

/// A property that loops over an object do not show.
pub(crate) fn hidden(value: JsValue) -> PropertyDescriptor {
    PropertyDescriptor::builder()
        .value(value)
        .writable(true)
        .enumerable(false)
        .configurable(true)
        .build()
}
