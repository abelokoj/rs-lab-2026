//! Steps, memory, and other state shared by every checked operation of one runtime.

use std::any::{Any, TypeId};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::rc::Rc;

use boa_engine::context::HostHooks;
use boa_engine::context::time::{Clock, JsInstant};
use boa_engine::error::RuntimeLimitError;
use boa_engine::realm::Realm;
use boa_engine::string::{JsStr, JsString};
use boa_engine::{Context, JsError, JsNativeError, JsObject, JsResult};
use rupdf_core::{CancelToken, Limits};

use crate::host::ScriptHost;
use crate::regex::{Budget, Program};
use crate::scope::HostFunction;

/// Bytes in one unit of the counts that `guard.rs` inserts.
pub(crate) const UNIT: usize = 16;
/// Shorter strings are charged a flat amount instead of being followed.
const SMALL_STRING: usize = 64;
/// Bytes of new strings between two looks at which are still in use.
const FIRST_SWEEP: usize = 1 << 20;
/// Steps charged for a full collection, which visits every object.
const COLLECT_STEPS: usize = 10_000;
/// Calls from Rust into Rust through script values, which use the native stack.
const MAX_NATIVE_DEPTH: usize = 100;
/// Compiled regular expressions kept for the next use, and the longest pattern worth keeping.
const MAX_PROGRAMS: usize = 32;
const MAX_KEPT_PATTERN: usize = 4096;
/// Host values between two removals of those the collector has freed.
const FIRST_SLOT_SWEEP: usize = 1024;

/// Why a script was stopped for good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    Steps,
    Memory,
    Depth,
    Cancelled,
}

/// A value kept for the script outside the collector's heap.
#[derive(Clone)]
pub(crate) enum Slot {
    Object(Rc<dyn Any>),
    Function(HostFunction),
}

/// Host values by token. The script side holds only the token, a plain counted string, so the
/// collector has nothing to trace. When this table holds the last copy, the value is unreachable.
struct Slots {
    values: HashMap<Rc<str>, Slot>,
    next: u64,
    sweep_at: usize,
}

/// Strings made by checked operations, held so that their reference counts can be read.
struct Strings {
    live: Vec<(JsString, usize)>,
    bytes: usize,
    sweep_at: usize,
}

impl Strings {
    fn sweep(&mut self) {
        // One reference left means that only this list still knows the string.
        self.live.retain(|(string, _)| string.refcount() != Some(1));
        self.bytes = self.live.iter().map(|(_, size)| size).sum();
    }
}

type ProgramKey = (Vec<u16>, String);
type ProgramCache = HashMap<ProgramKey, Rc<Program>>;

pub(crate) struct State {
    pub(crate) limits: Limits,
    pub(crate) host: Box<dyn ScriptHost>,
    /// The start of every helper's name, which scripts cannot guess.
    pub(crate) prefix: String,
    /// The hidden function that turns any iterable into an array.
    pub(crate) drain: OnceCell<JsObject>,
    /// The engine's own getters for `source` and each flag of a regular expression.
    pub(crate) regex_getters: OnceCell<Vec<JsObject>>,
    /// Prototypes of registered host classes.
    pub(crate) classes: RefCell<HashMap<TypeId, JsObject>>,
    /// The host object that stands behind the global object.
    pub(crate) global: RefCell<Option<Rc<dyn Any>>>,
    /// Successful changes of a prototype, which could join chains.
    pub(crate) relinks: Cell<u32>,
    cancel: RefCell<CancelToken>,
    steps: Cell<u64>,
    allocated: Cell<usize>,
    stop: Cell<Option<Stop>>,
    native_depth: Cell<usize>,
    strings: RefCell<Strings>,
    slots: RefCell<Slots>,
    approved: RefCell<Option<JsString>>,
    random: Cell<u64>,
    programs: RefCell<ProgramCache>,
}

impl State {
    pub(crate) fn new(limits: Limits, host: Box<dyn ScriptHost>) -> Self {
        let secret = RandomState::new().build_hasher().finish();
        Self {
            limits,
            host,
            prefix: format!("$rupdf{secret:016x}"),
            drain: OnceCell::new(),
            regex_getters: OnceCell::new(),
            classes: RefCell::default(),
            global: RefCell::default(),
            relinks: Cell::new(0),
            cancel: RefCell::default(),
            steps: Cell::new(0),
            allocated: Cell::new(0),
            stop: Cell::new(None),
            native_depth: Cell::new(0),
            strings: RefCell::new(Strings {
                live: Vec::new(),
                bytes: 0,
                sweep_at: FIRST_SWEEP,
            }),
            slots: RefCell::new(Slots {
                values: HashMap::new(),
                next: 0,
                sweep_at: FIRST_SLOT_SWEEP,
            }),
            approved: RefCell::default(),
            random: Cell::new(0x9E37_79B9_7F4A_7C15),
            programs: RefCell::default(),
        }
    }

    /// The state of the runtime that owns this context.
    pub(crate) fn of(context: &Context) -> JsResult<Rc<Self>> {
        context.get_data::<Rc<Self>>().cloned().ok_or_else(|| {
            JsNativeError::error()
                .with_message("no script runtime")
                .into()
        })
    }

    /// Starts the budgets again for a new call from the application.
    pub(crate) fn begin(&self) {
        self.steps.set(0);
        self.allocated.set(0);
        self.stop.set(None);
        self.native_depth.set(0);
    }

    pub(crate) fn set_cancel_token(&self, token: CancelToken) {
        self.cancel.replace(token);
    }

    pub(crate) fn stopped(&self) -> Option<Stop> {
        self.stop.get()
    }

    /// Stops the script. The error passes every `catch` and `finally`.
    pub(crate) fn halt(&self, stop: Stop) -> JsError {
        if self.stop.get().is_none() {
            self.stop.set(Some(stop));
        }
        RuntimeLimitError::LoopIteration.into()
    }

    /// Charges some steps, and looks whether the work was cancelled.
    pub(crate) fn step(&self, steps: usize) -> JsResult<()> {
        if let Some(stop) = self.stop.get() {
            return Err(self.halt(stop));
        }
        let total = self.steps.get().saturating_add(steps as u64);
        self.steps.set(total);
        if total > self.limits.max_script_steps {
            return Err(self.halt(Stop::Steps));
        }
        if self.cancel.borrow().is_cancelled() {
            return Err(self.halt(Stop::Cancelled));
        }
        Ok(())
    }

    /// Charges bytes for objects. They are never credited back, because the engine does not tell
    /// when it frees them.
    pub(crate) fn grow(&self, bytes: usize) -> JsResult<()> {
        let total = self.allocated.get().saturating_add(bytes);
        self.allocated.set(total);
        if total > self.limits.max_script_memory {
            return Err(self.halt(Stop::Memory));
        }
        Ok(())
    }

    /// Counts one more call from Rust into Rust until the guard is dropped.
    pub(crate) fn enter_native(&self) -> JsResult<NativeCall<'_>> {
        let depth = self.native_depth.get();
        if depth >= MAX_NATIVE_DEPTH {
            return Err(self.halt(Stop::Depth));
        }
        self.native_depth.set(depth + 1);
        Ok(NativeCall(&self.native_depth))
    }

    // ----- Strings -----

    /// Refuses a string that alone would be too large, before it is made.
    pub(crate) fn check_size(&self, bytes: usize) -> JsResult<()> {
        if bytes > self.limits.max_script_memory {
            return Err(self.halt(Stop::Memory));
        }
        self.step(bytes / 1024)
    }

    /// Follows a new string until nothing else refers to it.
    pub(crate) fn track(&self, string: &JsString) -> JsResult<()> {
        let size = byte_length(string.as_str());
        if size < SMALL_STRING {
            return self.grow(SMALL_STRING / 2);
        }
        if string.is_static() {
            return Ok(());
        }
        let limit = self.limits.max_script_memory;
        let mut strings = self.strings.borrow_mut();
        strings.live.push((string.clone(), size));
        strings.bytes = strings.bytes.saturating_add(size);
        if strings.bytes <= strings.sweep_at {
            return Ok(());
        }
        self.step(strings.live.len() / 8)?;
        strings.sweep();
        if strings.bytes > limit {
            // Unreachable objects may still hold strings.
            drop(strings);
            boa_engine::gc::force_collect();
            self.step(COLLECT_STEPS)?;
            strings = self.strings.borrow_mut();
            strings.sweep();
        }
        if strings.bytes > limit {
            return Err(self.halt(Stop::Memory));
        }
        strings.sweep_at = strings
            .bytes
            .saturating_mul(2)
            .clamp(FIRST_SWEEP.min(limit), limit);
        Ok(())
    }

    /// Joins strings into a new one.
    pub(crate) fn concat(&self, parts: &[JsStr<'_>]) -> JsResult<JsString> {
        let is_wide = parts.iter().any(|part| !part.is_latin1());
        let length = parts
            .iter()
            .fold(0_usize, |sum, part| sum.saturating_add(part.len()));
        self.check_size(length.saturating_mul(1 + usize::from(is_wide)))?;
        let joined = JsString::concat_array(parts);
        self.track(&joined)?;
        Ok(joined)
    }

    /// Copies a part of a string. The engine's own slices refer to the string they were cut from,
    /// and a long chain of them would overflow the stack when dropped.
    pub(crate) fn cut(&self, string: &JsString, start: usize, end: usize) -> JsResult<JsString> {
        let end = end.min(string.len());
        match string.as_str().get(start.min(end)..end) {
            Some(part) => self.concat(&[part]),
            None => Ok(JsString::default()),
        }
    }

    /// Makes a script string from Rust text.
    pub(crate) fn text(&self, text: &str) -> JsResult<JsString> {
        self.check_size(text.len())?;
        let string = JsString::from(text);
        self.track(&string)?;
        Ok(string)
    }

    // ----- Host values -----

    /// Stores a host value and returns the token that stands for it.
    pub(crate) fn insert(&self, slot: Slot) -> JsResult<Rc<str>> {
        self.grow(256)?;
        let mut slots = self.slots.borrow_mut();
        let mut unused = Vec::new();
        if slots.values.len() >= slots.sweep_at {
            unused = slots
                .values
                .extract_if(|token, _| Rc::strong_count(token) == 1)
                .collect();
            slots.sweep_at = (slots.values.len() * 2).max(FIRST_SLOT_SWEEP);
        }
        slots.next += 1;
        let token: Rc<str> = slots.next.to_string().into();
        slots.values.insert(token.clone(), slot);
        // Dropping a host value may run code that needs the table.
        drop(slots);
        drop(unused);
        Ok(token)
    }

    pub(crate) fn slot(&self, token: &str) -> Option<Slot> {
        self.slots.borrow().values.get(token).cloned()
    }

    // ----- Other services -----

    /// Allows the engine to compile this one text, which was just rewritten.
    pub(crate) fn approve(&self, text: JsString) {
        self.approved.replace(Some(text));
    }

    /// The next number of a fixed sequence between 0 and 1, so that results can be repeated.
    pub(crate) fn random(&self) -> f64 {
        let mut x = self.random.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.random.set(x);
        (x >> 11) as f64 / (1_u64 << 53) as f64
    }

    /// Compiles a regular expression, or finds it among the recent ones.
    pub(crate) fn program(&self, pattern: &JsString, flags: &str) -> JsResult<Rc<Program>> {
        let key = (pattern.to_vec(), flags.to_owned());
        if let Some(program) = self.programs.borrow().get(&key) {
            return Ok(program.clone());
        }
        self.step(pattern.len() / 4)?;
        let program = Program::compile(&key.0, flags)
            .map_err(|message| JsNativeError::syntax().with_message(message))?;
        let program = Rc::new(program);
        if pattern.len() <= MAX_KEPT_PATTERN {
            let mut programs = self.programs.borrow_mut();
            if programs.len() >= MAX_PROGRAMS {
                programs.clear();
            }
            programs.insert(key, program.clone());
        }
        Ok(program)
    }
}

pub(crate) struct NativeCall<'s>(&'s Cell<usize>);

impl Drop for NativeCall<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

/// Bytes a string takes in the engine.
pub(crate) fn byte_length(string: JsStr<'_>) -> usize {
    if string.is_latin1() {
        string.len()
    } else {
        string.len().saturating_mul(2)
    }
}

/// Charges the matcher's instructions as steps, sixteen for one.
pub(crate) struct Matching<'s>(pub(crate) &'s State);

impl Budget for Matching<'_> {
    type Error = JsError;

    fn spend(&mut self, instructions: u64) -> JsResult<()> {
        self.0
            .step(usize::try_from(instructions / 16).unwrap_or(usize::MAX))
    }

    fn too_large(&mut self) -> JsError {
        self.0.halt(Stop::Memory)
    }
}

/// Connects the engine to the clock of the host, and keeps it from compiling unchecked text.
pub(crate) struct Hooks(pub(crate) Rc<State>);

impl HostHooks for Hooks {
    fn ensure_can_compile_strings(
        &self,
        _realm: Realm,
        parameters: &[JsString],
        body: &JsString,
        _direct: bool,
        _context: &mut Context,
    ) -> JsResult<()> {
        // Parameters come with the `Function` constructor, and nobody has checked them.
        let approved = self.0.approved.take();
        if parameters.is_empty() && approved.is_some_and(|approved| approved == *body) {
            return Ok(());
        }
        Err(JsNativeError::eval()
            .with_message("text can only be run by calling eval directly")
            .into())
    }

    fn local_timezone_offset_seconds(&self, unix_time_seconds: i64) -> i32 {
        self.0.host.utc_offset(unix_time_seconds)
    }

    fn max_buffer_size(&self, _context: &mut Context) -> u64 {
        0
    }
}

impl Clock for Hooks {
    /// Only timers would use this, and there are none.
    fn now(&self) -> JsInstant {
        JsInstant::new(0, 0)
    }

    fn system_time_millis(&self) -> i64 {
        self.0.host.now()
    }
}
