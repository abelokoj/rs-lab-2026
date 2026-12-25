//! One isolated engine.

use std::fmt;
use std::rc::Rc;

use boa_engine::Context;
use boa_engine::module::IdleModuleLoader;
use rupdf_core::{CancelToken, Limits};

use crate::acrobat;
use crate::builtins;
use crate::class::Class;
use crate::error::ScriptError;
use crate::host::ScriptHost;
use crate::meter::{Hooks, State};
use crate::scope::{self, MAX_STACK, Scope};
use crate::value::{Object, Value};

/// An engine that runs scripts within limits.
///
/// Scripts have no access to files, the network, processes, timers, or modules. They reach only
/// what the application registers, and ask for effects through [`ScriptHost`].
///
/// `max_script_steps` and `max_script_memory` of [`Limits`] apply anew to each call of a method
/// here. A runtime must stay on one thread. Nested calls need native stack: give the thread 8 MiB,
/// which is more than the main thread of a Windows program has.
///
/// # Examples
///
/// ```
/// use rupdf_core::Limits;
/// use rupdf_js::{RefusingHost, Runtime, ScriptError, Value};
///
/// # fn run() -> Result<(), ScriptError> {
/// let mut runtime = Runtime::new(&Limits::default(), RefusingHost)?;
/// let value = runtime.evaluate("example", "[1, 2, 3].map(x => x * 2).join('-')")?;
/// assert_eq!(value, Value::from("2-4-6"));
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
pub struct Runtime {
    cx: Context,
    state: Rc<State>,
}

impl fmt::Debug for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Runtime")
            .field("limits", &self.state.limits)
            .finish_non_exhaustive()
    }
}

impl Runtime {
    /// Makes an engine with only the built-in objects of the language.
    ///
    /// # Errors
    ///
    /// Fails if the limits are too small for the built-in objects, or if the engine cannot start.
    pub fn new(limits: &Limits, host: impl ScriptHost + 'static) -> Result<Self, ScriptError> {
        let state = Rc::new(State::new(*limits, Box::new(host)));
        let hooks = Rc::new(Hooks(state.clone()));
        let mut cx = Context::builder()
            .host_hooks(hooks.clone())
            .clock(hooks)
            .module_loader(Rc::new(IdleModuleLoader))
            .build()
            .map_err(|error| ScriptError::Engine(error.to_string()))?;
        cx.insert_data(state.clone());
        let engine = cx.runtime_limits_mut();
        engine.set_recursion_limit(limits.max_depth.clamp(16, 256));
        engine.set_stack_size_limit(MAX_STACK);
        engine.set_backtrace_limit(16);
        let mut runtime = Self { cx, state };
        runtime.enter(|scope| scope.attempt(builtins::install))?;
        Ok(runtime)
    }

    /// Lets another thread stop scripts through this token.
    pub fn set_cancel_token(&mut self, token: CancelToken) {
        self.state.set_cancel_token(token);
    }

    /// Works with the engine. Everything done inside shares one set of limits.
    pub fn enter<R>(&mut self, work: impl FnOnce(&mut Scope<'_>) -> R) -> R {
        self.state.begin();
        work(&mut Scope {
            cx: &mut self.cx,
            state: self.state.clone(),
        })
    }

    /// Runs a script and returns the value of its last statement. `name` appears in errors.
    ///
    /// # Errors
    ///
    /// Fails if the text is not a valid script, if it throws, or if it reaches a limit.
    pub fn evaluate(&mut self, name: &str, source: &str) -> Result<Value, ScriptError> {
        self.enter(|scope| scope.evaluate(name, source))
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
        self.enter(|scope| scope.call(function, this, arguments))
    }

    /// Sets a global variable.
    ///
    /// # Errors
    ///
    /// Fails if the value is larger than the limits allow, or if the name is read-only.
    pub fn set_global(&mut self, name: &str, value: &Value) -> Result<(), ScriptError> {
        self.enter(|scope| {
            let global = scope.global();
            scope.set(&global, name, value)
        })
    }

    /// Makes a host class known, so that [`Scope::create`] can make its objects.
    ///
    /// # Errors
    ///
    /// Fails if the engine refuses a member, such as one named like a fixed global.
    pub fn register<T: 'static>(&mut self, class: &Class<T>) -> Result<(), ScriptError> {
        self.enter(|scope| scope.attempt(|scope| class.install(scope)))
    }

    /// Puts a host value behind the global object.
    ///
    /// Its methods and properties become global, both as `this.name` and as `name`. Acrobat
    /// scripts see their document this way.
    ///
    /// # Errors
    ///
    /// Fails if the engine refuses a member, such as one named like a fixed global.
    pub fn set_global_object<T: 'static>(
        &mut self,
        class: &Class<T>,
        value: T,
    ) -> Result<Rc<T>, ScriptError> {
        let value = Rc::new(value);
        self.enter(|scope| {
            scope.attempt(|scope| {
                let global = scope.cx.global_object();
                class.define_members(scope, &global)?;
                scope::set_global_value(&scope.state, value.clone());
                Ok(())
            })
        })?;
        Ok(value)
    }

    /// Adds Acrobat's `util`, `color`, `console`, and `app` objects and the `AF` functions of its
    /// forms.
    ///
    /// The `AF` functions work on a global object named `event`, which the caller sets before each
    /// call. The design note lists the properties they use.
    ///
    /// # Errors
    ///
    /// Fails if the limits are too small for these objects.
    pub fn install_acrobat(&mut self) -> Result<(), ScriptError> {
        self.enter(acrobat::install)
    }
}
