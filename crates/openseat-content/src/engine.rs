//! Evaluation of definitions. Everything that touches the Starlark library's
//! evaluator is here, in `builtins.rs` and in `values.rs`; the rest of the
//! crate sees JSON values and [`Failure`].
//!
//! Each evaluation runs on a thread of its own. The script reads the bundle
//! through messages to the calling thread, so the evaluation thread holds no
//! borrowed data and can be left behind if it does not stop in time.
//!
//! The limits are best-effort; see [`Limits`].

use crate::builtins;
use crate::values;
use openseat_types::ports::{BundleFacts, FileEntry};
use starlark::codemap::FileSpanRef;
use starlark::environment::{FrozenModule, Module};
use starlark::eval::{BeforeStmtFunc, BeforeStmtFuncDyn, Evaluator};
use starlark::syntax::{AstModule, Dialect, DialectTypes};
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::structs::StructRef;
use starlark::values::tuple::TupleRef;
use starlark::values::{Heap, UnpackValue, Value};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Limits for evaluating a definition: the `content_types.*` keys of the
/// configuration.
///
/// They guard against mistakes in a definition, not against an attacker.
/// Reaching one ends the evaluation with `plan.script_limit`.
///
/// *   `eval_timeout`: the evaluator looks at the clock every thousand
///     function calls and loop iterations. The caller also stops waiting a
///     quarter of a second after the limit, whatever the script is doing; an
///     evaluation that is inside one long operation then goes on in the
///     background until its next look at the clock, and its result is
///     dropped. An evaluation is also stopped after fifty million calls and
///     iterations.
/// *   `eval_memory`: the peak size of the script's heap, plus a charge for
///     every file content handed to it (the size of a text, four times the
///     size of a parsed JSON or TOML file). Checked before each statement of
///     the script and when a file is read. It is not checked inside one
///     statement: a single expression that builds a very large value has
///     built it before the limit is seen. Memory the Starlark library keeps
///     outside the script's heap (the tables of dicts) is not counted.
/// *   `max_file`: a larger file reads as `None`; it is never asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    pub eval_timeout: Duration,
    pub eval_memory: u64,
    pub max_file: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            eval_timeout: Duration::from_secs(2),
            eval_memory: 64 * 1024 * 1024,
            max_file: 1024 * 1024,
        }
    }
}

/// How long the caller waits beyond the time limit for the evaluation thread
/// to report the limit itself, with a better message.
const GRACE: Duration = Duration::from_millis(250);

/// The deepest call chain of a script. Starlark has no recursion, so a
/// correct definition is far below this.
const MAX_CALL_DEPTH: usize = 64;

/// Function calls and loop iterations of one evaluation, in thousands.
/// Deterministic, unlike the clock: the same runaway script fails the same
/// way on a slow and on a fast machine.
const MAX_KILOTICKS: u64 = 50_000;

/// The stack of an evaluation thread.
const THREAD_STACK: usize = 8 * 1024 * 1024;

/// Bounds on a value a script returns.
const MAX_RESULT_DEPTH: usize = 12;
const MAX_RESULT_NODES: usize = 10_000;
const MAX_RESULT_TEXT: usize = 256 * 1024;

/// Why an evaluation did not produce a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// A limit was reached.
    Limit(String),
    /// The script called `fail(code, message)`.
    Fail { code: String, message: String },
    /// Anything else: the definition is wrong. The text's first line says
    /// what; the rest, if any, says where.
    Script(String),
    /// As `Script`, where the line of the definition is known. Lines are
    /// counted from 1.
    Located(String, u32),
}

impl Failure {
    /// A fault of the definition, with its line where the evaluator
    /// names one.
    fn script(error: &starlark::Error) -> Failure {
        let text = describe(error);
        match error.span() {
            Some(span) => {
                let line = span.resolve_span().begin.line;
                Failure::Located(text, u32::try_from(line).unwrap_or(u32::MAX - 1) + 1)
            }
            None => Failure::Script(text),
        }
    }
}

/// What the script is being asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Load,
    Detect,
    Plan,
}

/// The file list of a bundle, copied once per call so that the evaluation
/// thread owns what it reads.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    pub files: Vec<FileEntry>,
    by_path: HashMap<String, usize>,
}

impl Listing {
    pub fn of(facts: &dyn BundleFacts) -> Arc<Listing> {
        let files = facts.files().to_vec();
        let by_path = files
            .iter()
            .enumerate()
            .map(|(n, f)| (f.path.clone(), n))
            .collect();
        Arc::new(Listing { files, by_path })
    }

    pub fn get(&self, path: &str) -> Option<&FileEntry> {
        self.by_path.get(path).map(|n| &self.files[*n])
    }
}

/// The arguments of `plan`, as JSON.
#[derive(Clone, Debug)]
pub(crate) struct PlanInput {
    /// Name to text or null.
    pub settings: serde_json::Map<String, serde_json::Value>,
    /// The names of the settings `[runtime]` sets itself, sorted: a value
    /// that is written there is not told from a default otherwise.
    pub settings_given: Vec<String>,
    pub space_name: String,
    pub base_path: String,
    pub platform: crate::registry::Platform,
    /// The declared parameters, name to type: `ctx.params`.
    pub params: std::collections::BTreeMap<String, openseat_types::params::ParamType>,
}

/// A loaded definition.
pub(crate) struct Loaded {
    /// The arguments of `content_type(...)`.
    pub declaration: serde_json::Value,
    pub module: FrozenModule,
    /// The unstable parts of the interface the top level of the
    /// definition used.
    pub unstable: Vec<String>,
}

/// What a call of `detect` or `plan` returned.
#[derive(Debug)]
pub(crate) struct Returned {
    pub value: serde_json::Value,
    /// The unstable parts of the interface the call used.
    pub unstable: Vec<String>,
}

/// A failed call.
#[derive(Debug)]
pub(crate) struct Failed {
    pub failure: Failure,
    /// Files the script asked for and did not get because of their size.
    pub oversized: Vec<String>,
}

impl From<Failure> for Failed {
    fn from(failure: Failure) -> Self {
        Failed {
            failure,
            oversized: Vec::new(),
        }
    }
}

type ReadFile = Box<dyn Fn(&str) -> Option<Vec<u8>>>;

thread_local! {
    /// The host of the evaluation this thread was started for.
    static CURRENT: RefCell<Option<Rc<Host>>> = const { RefCell::new(None) };
}

/// What the built-in functions can reach during one evaluation. It lives on
/// the evaluation thread, which runs one evaluation and ends.
pub(crate) struct Host {
    phase: Phase,
    limits: Limits,
    deadline: Instant,
    abandoned: Arc<AtomicBool>,
    listing: Arc<Listing>,
    read_file: ReadFile,
    kiloticks: Cell<u64>,
    charged: Cell<u64>,
    limit_hit: RefCell<Option<String>>,
    failure: RefCell<Option<(String, String)>>,
    declaration: RefCell<Option<serde_json::Value>>,
    oversized: RefCell<BTreeSet<String>>,
    unstable: RefCell<BTreeSet<String>>,
}

impl Host {
    /// The host of the evaluation running on this thread.
    pub fn current() -> Rc<Host> {
        CURRENT
            .with(|current| current.borrow().clone())
            .expect("definitions are evaluated only on a thread that has a host")
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn listing(&self) -> &Listing {
        &self.listing
    }

    /// Records `content_type(...)`. False if it was called before.
    pub fn declare(&self, declaration: serde_json::Value) -> bool {
        self.declaration.borrow_mut().replace(declaration).is_none()
    }

    /// Records that the script used an unstable part of the interface.
    pub fn mark_unstable(&self, part: &str) {
        self.unstable.borrow_mut().insert(part.to_owned());
    }

    fn unstable(&self) -> Vec<String> {
        self.unstable.borrow().iter().cloned().collect()
    }

    /// Records `fail(code, message)`.
    pub fn fail(&self, code: &str, message: &str) {
        *self.failure.borrow_mut() = Some((code.to_owned(), message.to_owned()));
    }

    /// The content of a listed file, or `None` if it is absent, too large,
    /// or has a name that could lead outside the bundle.
    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        if !values::is_plain_path(path) {
            return None;
        }
        let entry = self.listing.get(path)?;
        if entry.size > self.limits.max_file {
            self.oversized.borrow_mut().insert(path.to_owned());
            return None;
        }
        let content = (self.read_file)(path)?;
        // The list may be wrong about the size.
        if content.len() as u64 > self.limits.max_file {
            self.oversized.borrow_mut().insert(path.to_owned());
            return None;
        }
        Some(content)
    }

    /// Counts memory given to the script outside its own heap. An error
    /// means the memory limit is reached.
    pub fn charge(&self, bytes: u64) -> Result<(), ScriptFault> {
        let total = self.charged.get().saturating_add(bytes);
        self.charged.set(total);
        if total > self.limits.eval_memory {
            let message = self.memory_message();
            *self.limit_hit.borrow_mut() = Some(message.clone());
            return Err(ScriptFault(message));
        }
        Ok(())
    }

    /// Looks at the clock and the abandon flag. Work done inside one call,
    /// such as a glob over a long listing, calls this now and then, because
    /// the evaluator itself looks only every thousand calls. An error means
    /// the time limit is reached.
    pub fn check_time(&self) -> Result<(), ScriptFault> {
        if let Some(message) = self.limit_hit.borrow().clone() {
            return Err(ScriptFault(message));
        }
        if self.abandoned.load(Ordering::Relaxed) || Instant::now() >= self.deadline {
            let message = format!(
                "the evaluation ran longer than {} ms",
                self.limits.eval_timeout.as_millis()
            );
            *self.limit_hit.borrow_mut() = Some(message.clone());
            return Err(ScriptFault(message));
        }
        Ok(())
    }

    fn memory_message(&self) -> String {
        format!(
            "the evaluation used more than {} MiB of memory",
            self.limits.eval_memory / (1024 * 1024)
        )
    }

    /// True if the script's heap and the charges are over the memory limit.
    fn over_memory(&self, heap: Heap<'_>) -> bool {
        if self.limit_hit.borrow().is_some() {
            return true;
        }
        let over = (heap.peak_allocated_bytes() as u64).saturating_add(self.charged.get())
            > self.limits.eval_memory;
        if over {
            *self.limit_hit.borrow_mut() = Some(self.memory_message());
        }
        over
    }

    /// Called by the evaluator every thousand calls and loop iterations.
    /// True stops the evaluation.
    fn over_limit(&self, heap: Heap<'_>) -> bool {
        if self.limit_hit.borrow().is_some() {
            return true;
        }
        let kiloticks = self.kiloticks.get() + 1;
        self.kiloticks.set(kiloticks);
        let hit = if self.abandoned.load(Ordering::Relaxed) || Instant::now() >= self.deadline {
            Some(format!(
                "the evaluation ran longer than {} ms",
                self.limits.eval_timeout.as_millis()
            ))
        } else if kiloticks > MAX_KILOTICKS {
            Some(format!(
                "the evaluation ran more than {MAX_KILOTICKS} thousand steps"
            ))
        } else if (heap.peak_allocated_bytes() as u64).saturating_add(self.charged.get())
            > self.limits.eval_memory
        {
            Some(self.memory_message())
        } else {
            None
        };
        match hit {
            Some(message) => {
                *self.limit_hit.borrow_mut() = Some(message);
                true
            }
            None => false,
        }
    }

    /// Turns the evaluator's error into the reason that matters most.
    fn classify(&self, error: &starlark::Error) -> Failure {
        if let Some(message) = self.limit_hit.borrow().clone() {
            return Failure::Limit(message);
        }
        if let Some((code, message)) = self.failure.borrow().clone() {
            return Failure::Fail { code, message };
        }
        if matches!(error.kind(), starlark::ErrorKind::StackOverflow(_)) {
            return Failure::Script(format!(
                "calls are nested more than {MAX_CALL_DEPTH} deep; recursion is not available in a definition"
            ));
        }
        Failure::script(error)
    }

    fn oversized(&self) -> Vec<String> {
        self.oversized.borrow().iter().cloned().collect()
    }
}

/// The evaluator's error as text: what went wrong on the first line, then
/// the place in the definition.
fn describe(error: &starlark::Error) -> String {
    let what = format!("{}", error.without_diagnostic());
    let what = what.lines().next().unwrap_or_default().trim().to_owned();
    let full = format!("{error}");
    let full = full.trim_end();
    if full == what {
        what
    } else {
        format!("{what}\n{full}")
    }
}

/// An error a built-in function reports to the script's caller.
#[derive(Debug)]
pub(crate) struct ScriptFault(pub String);

impl std::fmt::Display for ScriptFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScriptFault {}

impl ScriptFault {
    pub fn err<T>(message: impl Into<String>) -> starlark::Result<T> {
        Err(starlark::Error::new_other(ScriptFault(message.into())))
    }
}

impl From<ScriptFault> for starlark::Error {
    fn from(fault: ScriptFault) -> Self {
        starlark::Error::new_other(fault)
    }
}

/// The language a definition is written in: Starlark without `load` and
/// without the extensions of the library.
fn dialect() -> Dialect {
    Dialect {
        enable_def: true,
        enable_lambda: true,
        enable_load: false,
        enable_keyword_only_arguments: true,
        enable_positional_only_arguments: false,
        enable_types: DialectTypes::Disable,
        enable_load_reexport: false,
        enable_top_level_stmt: false,
        enable_f_strings: false,
        ..Dialect::Standard
    }
}

enum Message<T> {
    Read(String),
    Done(T),
}

/// Runs `job` on a new thread and serves its file reads from `facts` until
/// it finishes or the time limit passes.
fn on_thread<T: Send + 'static>(
    phase: Phase,
    limits: &Limits,
    listing: Arc<Listing>,
    facts: Option<&dyn BundleFacts>,
    job: impl FnOnce(&Host) -> T + Send + 'static,
) -> Result<T, Failure> {
    let (to_caller, from_thread) = mpsc::channel::<Message<T>>();
    let (to_thread, from_caller) = mpsc::channel::<Option<Vec<u8>>>();
    let abandoned = Arc::new(AtomicBool::new(false));
    let deadline = Instant::now() + limits.eval_timeout;

    let thread_limits = limits.clone();
    let thread_abandoned = Arc::clone(&abandoned);
    let spawned = std::thread::Builder::new()
        .name("openseat-content-eval".to_owned())
        .stack_size(THREAD_STACK)
        .spawn(move || {
            let requests = to_caller.clone();
            let read_file: ReadFile = Box::new(move |path| {
                requests.send(Message::Read(path.to_owned())).ok()?;
                from_caller.recv().ok().flatten()
            });
            let host = Rc::new(Host {
                phase,
                limits: thread_limits,
                deadline,
                abandoned: thread_abandoned,
                listing,
                read_file,
                kiloticks: Cell::new(0),
                charged: Cell::new(0),
                limit_hit: RefCell::new(None),
                failure: RefCell::new(None),
                declaration: RefCell::new(None),
                oversized: RefCell::new(BTreeSet::new()),
                unstable: RefCell::new(BTreeSet::new()),
            });
            CURRENT.with(|current| *current.borrow_mut() = Some(Rc::clone(&host)));
            let result = job(&host);
            // The caller may have stopped waiting.
            let _ = to_caller.send(Message::Done(result));
        });
    if let Err(e) = spawned {
        return Err(Failure::Script(format!(
            "could not start a thread to evaluate the definition: {e}"
        )));
    }

    loop {
        let wait = (deadline + GRACE).saturating_duration_since(Instant::now());
        match from_thread.recv_timeout(wait) {
            Ok(Message::Done(result)) => return Ok(result),
            Ok(Message::Read(path)) => {
                let content = facts.and_then(|f| f.read(&path, limits.max_file));
                if to_thread.send(content).is_err() {
                    return Err(Failure::Script(
                        "the evaluation thread stopped without a result".to_owned(),
                    ));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                abandoned.store(true, Ordering::Relaxed);
                return Err(Failure::Limit(format!(
                    "the evaluation ran longer than {} ms and did not stop when asked",
                    limits.eval_timeout.as_millis()
                )));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Failure::Script(
                    "the evaluation thread stopped without a result".to_owned(),
                ));
            }
        }
    }
}

/// Checks the memory limit before each statement.
struct MemoryWatch;

impl<'e> BeforeStmtFuncDyn<'e> for MemoryWatch {
    fn call<'v>(
        &mut self,
        _span: FileSpanRef,
        _continued: bool,
        eval: &mut Evaluator<'v, '_, 'e>,
    ) -> starlark::Result<()> {
        let host = Host::current();
        if host.over_memory(eval.heap()) {
            return ScriptFault::err(host.memory_message());
        }
        Ok(())
    }
}

fn evaluator<'v, 'a>(module: &'a Module<'v>, host: &'a Host) -> Evaluator<'v, 'a, 'a> {
    let mut eval = Evaluator::new(module);
    let heap = module.heap();
    eval.set_check_cancelled(Box::new(move || host.over_limit(heap)));
    eval.before_stmt_for_dap(BeforeStmtFunc::from_dyn(Box::new(MemoryWatch)));
    eval.set_max_callstack_size(MAX_CALL_DEPTH)
        .expect("the depth is not zero and is set once");
    eval
}

/// Evaluates the text of a definition once and keeps its functions.
pub(crate) fn load(file_name: &str, text: &str, limits: &Limits) -> Result<Loaded, Failure> {
    let file_name = file_name.to_owned();
    let text = text.to_owned();
    on_thread(
        Phase::Load,
        limits,
        Arc::new(Listing::default()),
        None,
        move |host| load_on_thread(&file_name, text, host),
    )?
}

fn load_on_thread(file_name: &str, text: String, host: &Host) -> Result<Loaded, Failure> {
    // Before the parser, which has no bound of its own on how deeply an
    // expression nests and would use up this thread's stack.
    crate::shape::check(&text).map_err(|deep| Failure::Located(deep.message, deep.line))?;
    let ast = AstModule::parse(file_name, text, &dialect()).map_err(|e| Failure::script(&e))?;
    if !ast.loads().is_empty() {
        return Err(Failure::Script(
            "`load` is not available in a definition".to_owned(),
        ));
    }
    Module::with_temp_heap(|module| {
        {
            let mut eval = evaluator(&module, host);
            eval.eval_module(ast, builtins::globals())
                .map_err(|e| host.classify(&e))?;
        }
        let declaration = host.declaration.borrow_mut().take().ok_or_else(|| {
            Failure::Script("the definition does not call content_type(...)".to_owned())
        })?;
        for name in ["detect", "plan"] {
            match module.get(name) {
                Some(value) if value.get_type() == "function" => {}
                Some(value) => {
                    return Err(Failure::Script(format!(
                        "`{name}` is a {}; it must be a function",
                        value.get_type()
                    )));
                }
                None => {
                    return Err(Failure::Script(format!(
                        "the definition has no function `{name}`"
                    )));
                }
            }
        }
        let module = module
            .freeze()
            .map_err(|e| Failure::Script(format!("the definition could not be kept: {e:?}")))?;
        Ok(Loaded {
            declaration,
            module,
            unstable: host.unstable(),
        })
    })
}

/// Calls `detect(bundle)`.
pub(crate) fn detect(
    module: &FrozenModule,
    listing: Arc<Listing>,
    facts: &dyn BundleFacts,
    limits: &Limits,
) -> Result<serde_json::Value, Failed> {
    call(module, Phase::Detect, None, listing, facts, limits).map(|returned| returned.value)
}

/// Calls `plan(ctx)`.
pub(crate) fn plan(
    module: &FrozenModule,
    input: PlanInput,
    listing: Arc<Listing>,
    facts: &dyn BundleFacts,
    limits: &Limits,
) -> Result<Returned, Failed> {
    call(module, Phase::Plan, Some(input), listing, facts, limits)
}

fn call(
    module: &FrozenModule,
    phase: Phase,
    input: Option<PlanInput>,
    listing: Arc<Listing>,
    facts: &dyn BundleFacts,
    limits: &Limits,
) -> Result<Returned, Failed> {
    let frozen = module.clone();
    on_thread(phase, limits, listing, Some(facts), move |host| {
        let result = call_on_thread(&frozen, input.as_ref(), host);
        result
            .map(|value| Returned {
                value,
                unstable: host.unstable(),
            })
            .map_err(|failure| Failed {
                failure,
                oversized: host.oversized(),
            })
    })?
}

fn call_on_thread(
    frozen: &FrozenModule,
    input: Option<&PlanInput>,
    host: &Host,
) -> Result<serde_json::Value, Failure> {
    let name = match host.phase {
        Phase::Plan => "plan",
        _ => "detect",
    };
    let function = frozen
        .get(name)
        .map_err(|e| Failure::Script(format!("the definition has no function `{name}`: {e}")))?;
    Module::with_temp_heap(|module| {
        let heap = module.heap();
        let function = heap.access_owned_frozen_value(&function);
        let bundle = values::bundle_value(heap, host).map_err(|e| host.classify(&e))?;
        let argument = match input {
            Some(input) => values::ctx_value(heap, bundle, input),
            None => bundle,
        };
        let mut eval = evaluator(&module, host);
        let returned = eval
            .eval_function(function, &[argument], &[])
            .map_err(|e| host.classify(&e))?;
        // A limit may have been reached in the last steps without an error.
        if host.over_limit(heap) {
            let message = host.limit_hit.borrow().clone().unwrap_or_default();
            return Err(Failure::Limit(message));
        }
        value_to_json(returned)
            .map_err(|e| Failure::Script(format!("`{name}` returned a value that {e}")))
    })
}

struct Budget {
    nodes: usize,
    text: usize,
}

/// Copies a value a script built into JSON, within the bounds on results.
pub(crate) fn value_to_json(value: Value<'_>) -> Result<serde_json::Value, String> {
    let mut budget = Budget {
        nodes: MAX_RESULT_NODES,
        text: MAX_RESULT_TEXT,
    };
    to_json(value, 0, &mut budget)
}

impl Budget {
    fn node(&mut self) -> Result<(), String> {
        self.nodes = self
            .nodes
            .checked_sub(1)
            .ok_or_else(|| format!("has more than {MAX_RESULT_NODES} parts"))?;
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<String, String> {
        self.text = self
            .text
            .checked_sub(text.len())
            .ok_or_else(|| format!("holds more than {} KiB of text", MAX_RESULT_TEXT / 1024))?;
        Ok(text.to_owned())
    }
}

/// Copies a returned value out of the script's heap. Bounded in depth and
/// size, because the value is the script's.
fn to_json(
    value: Value<'_>,
    depth: usize,
    budget: &mut Budget,
) -> Result<serde_json::Value, String> {
    use serde_json::Value as Json;
    if depth > MAX_RESULT_DEPTH {
        return Err(format!("is nested more than {MAX_RESULT_DEPTH} deep"));
    }
    budget.node()?;
    if value.is_none() {
        return Ok(Json::Null);
    }
    if let Some(b) = value.unpack_bool() {
        return Ok(Json::Bool(b));
    }
    if let Some(text) = value.unpack_str() {
        return Ok(Json::String(budget.text(text)?));
    }
    if value.get_type() == "int" {
        return match i64::unpack_value(value) {
            Ok(Some(n)) => Ok(Json::from(n)),
            _ => Err("holds an integer that is too large".to_owned()),
        };
    }
    if let Some(list) = ListRef::from_value(value) {
        return list
            .iter()
            .map(|item| to_json(item, depth + 1, budget))
            .collect::<Result<Vec<_>, _>>()
            .map(Json::Array);
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        return tuple
            .iter()
            .map(|item| to_json(item, depth + 1, budget))
            .collect::<Result<Vec<_>, _>>()
            .map(Json::Array);
    }
    if let Some(dict) = DictRef::from_value(value) {
        let mut object = serde_json::Map::new();
        for (key, item) in dict.iter() {
            let key = key
                .unpack_str()
                .ok_or_else(|| format!("has a dict key of type {}", key.get_type()))?;
            object.insert(budget.text(key)?, to_json(item, depth + 1, budget)?);
        }
        return Ok(Json::Object(object));
    }
    if let Some(fields) = StructRef::from_value(value) {
        let mut object = serde_json::Map::new();
        for (key, item) in fields.iter() {
            object.insert(
                budget.text(key.as_str())?,
                to_json(item, depth + 1, budget)?,
            );
        }
        return Ok(Json::Object(object));
    }
    Err(format!("holds a value of type {}", value.get_type()))
}
