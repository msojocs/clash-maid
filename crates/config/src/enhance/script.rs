//! Script 增强：在 boa 中执行用户的 `main(config, profileName)`（docs/04-config.md §6.3）。
//! 保存 PAC 脚本之前的检查也用同样的执行环境。
//!
//! boa 无法从外部中断，脚本在独立线程中执行，超时后放弃等待，线程由迭代和递归上限保证最终停下。
//! boa 自带的 `JSON.stringify` 和 `JsValue::to_json` 递归时没有深度上限，返回值改由这里的导出器转换，
//! 导出器限制嵌套深度和总大小。

use std::cell::RefCell;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::Duration;

use boa_engine::builtins::promise::PromiseState;
use boa_engine::object::ObjectInitializer;
use boa_engine::object::builtins::JsPromise;
use boa_engine::property::Attribute;
use boa_engine::{
    Context, JsError, JsObject, JsResult, JsString, JsValue, JsVariant, NativeFunction, Source, js_string,
};
use serde_json::Value as Json;
use serde_yaml_ng::{Mapping, Value};

use super::{ChainLog, ChainLogLevel};
use crate::yaml;

/// 脚本线程的原生栈。导出器和 boa 的解析器都会递归。
const SCRIPT_STACK_BYTES: usize = 32 << 20;
/// 返回值的最大嵌套深度，同时用来发现循环引用
const MAX_DEPTH: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptLimits {
    /// 一次函数调用中循环迭代的总次数上限
    pub loop_iterations: u64,
    /// 调用深度上限
    pub recursion: usize,
    /// 虚拟机值栈的容量（元素个数）
    pub stack_size: usize,
    pub timeout: Duration,
    /// 传入和返回的配置序列化成 JSON 后的大小上限
    pub max_io_bytes: usize,
    pub max_console_entries: usize,
    pub max_console_bytes: usize,
}

impl Default for ScriptLimits {
    fn default() -> Self {
        Self {
            loop_iterations: 10_000_000,
            recursion: 512,
            stack_size: 1 << 20,
            timeout: Duration::from_secs(5),
            max_io_bytes: 10 << 20,
            max_console_entries: 1000,
            max_console_bytes: 1 << 20,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScriptError {
    #[error("the config passed to the script exceeds {0} bytes")]
    InputTooLarge(usize),
    #[error("the config returned by the script exceeds {0} bytes")]
    OutputTooLarge(usize),
    #[error("the script did not finish within {0:?}")]
    Timeout(Duration),
    #[error("the script does not define a `main` function")]
    NoMain,
    #[error("the PAC script does not define a `FindProxyForURL` function")]
    NoFindProxyForUrl,
    #[error("`main` must return an object, got {0}")]
    NotObject(&'static str),
    #[error("{0}")]
    Js(String),
    #[error("the script engine crashed")]
    Crashed,
    #[error("cannot convert the config: {0}")]
    Convert(String),
}

#[derive(Debug)]
pub struct ScriptRun {
    pub result: Result<Mapping, ScriptError>,
    /// console 输出，按调用顺序
    pub logs: Vec<ChainLog>,
}

/// 执行脚本，最多阻塞 `limits.timeout`。失败时 `result` 是错误，`logs` 仍包含失败前的 console 输出。
pub fn run_script(code: &str, config: &Mapping, profile_name: &str, limits: &ScriptLimits) -> ScriptRun {
    let console = Arc::new(Mutex::new(ConsoleBuf::new(limits)));
    let result = execute(code, config, profile_name, limits, &console);
    let logs = std::mem::take(&mut lock(&console).logs);
    ScriptRun { result, logs }
}

fn execute(
    code: &str,
    config: &Mapping,
    profile_name: &str,
    limits: &ScriptLimits,
    console: &Arc<Mutex<ConsoleBuf>>,
) -> Result<Mapping, ScriptError> {
    let input = yaml::mapping_to_json(config).map_err(ScriptError::Convert)?;
    let mut counter = ByteCounter { written: 0, limit: limits.max_io_bytes };
    if serde_json::to_writer(&mut counter, &input).is_err() {
        return Err(ScriptError::InputTooLarge(limits.max_io_bytes));
    }

    let job = Job {
        code: code.to_owned(),
        input: Json::Object(input),
        profile_name: profile_name.to_owned(),
        limits: limits.clone(),
        console: console.clone(),
    };
    on_script_thread(limits.timeout, move || job.run())
}

/// PAC 环境里辅助函数的替身，让顶层代码调用它们时不报错。用赋值定义（可配置的属性），
/// 用户脚本可以用 `function`、`let` 等重新声明
const PAC_STUBS: &str = r#"
globalThis.isPlainHostName = () => false;
globalThis.dnsDomainIs = () => false;
globalThis.localHostOrDomainIs = () => false;
globalThis.isResolvable = () => false;
globalThis.isInNet = () => false;
globalThis.dnsResolve = () => "127.0.0.1";
globalThis.myIpAddress = () => "127.0.0.1";
globalThis.dnsDomainLevels = () => 0;
globalThis.shExpMatch = () => false;
globalThis.weekdayRange = () => false;
globalThis.dateRange = () => false;
globalThis.timeRange = () => false;
globalThis.alert = () => {};
"#;

/// 保存 PAC 之前的检查（docs/07-platform.md §2.4）：执行顶层代码，确认定义了 `FindProxyForURL` 函数。
/// 资源限制与 Script 增强相同，不调用这个函数
pub fn check_pac(code: &str, limits: &ScriptLimits) -> Result<(), ScriptError> {
    let (code, limits) = (code.to_owned(), limits.clone());
    on_script_thread(limits.timeout, move || {
        let mut ctx = limited_context(&limits);
        ctx.eval(Source::from_bytes(PAC_STUBS)).map_err(|e| js_error(e, &mut ctx))?;
        ctx.eval(Source::from_bytes(&code)).map_err(|e| js_error(e, &mut ctx))?;
        let find =
            ctx.global_object().get(js_string!("FindProxyForURL"), &mut ctx).map_err(|e| js_error(e, &mut ctx))?;
        find.as_callable().map(drop).ok_or(ScriptError::NoFindProxyForUrl)
    })
}

/// 在独立线程中执行 `job`，最多等待 `timeout`
fn on_script_thread<T: Send + 'static>(
    timeout: Duration,
    job: impl FnOnce() -> Result<T, ScriptError> + Send + 'static,
) -> Result<T, ScriptError> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("cm-script".into())
        .stack_size(SCRIPT_STACK_BYTES)
        .spawn(move || {
            let _ = tx.send(job());
        })
        .map_err(|e| ScriptError::Js(format!("cannot start the script thread: {e}")))?;

    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            tracing::warn!(?timeout, "script timed out, abandoning its thread");
            Err(ScriptError::Timeout(timeout))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(ScriptError::Crashed),
    }
}

fn limited_context(limits: &ScriptLimits) -> Context {
    let mut ctx = Context::default();
    let runtime = ctx.runtime_limits_mut();
    runtime.set_loop_iteration_limit(limits.loop_iterations);
    runtime.set_recursion_limit(limits.recursion);
    runtime.set_stack_size_limit(limits.stack_size);
    ctx
}

struct Job {
    code: String,
    input: Json,
    profile_name: String,
    limits: ScriptLimits,
    console: Arc<Mutex<ConsoleBuf>>,
}

impl Job {
    /// 在脚本线程中执行
    fn run(self) -> Result<Mapping, ScriptError> {
        let mut ctx = limited_context(&self.limits);

        // 在用户代码运行之前取出 Object.keys，脚本改写它不会影响导出
        let object_keys = original_object_keys(&mut ctx).map_err(|e| js_error(e, &mut ctx))?;
        let _hook = HookGuard::install(Hook { console: self.console, keys: object_keys.clone() });
        register_console(&mut ctx).map_err(|e| js_error(e, &mut ctx))?;

        ctx.eval(Source::from_bytes(&self.code)).map_err(|e| js_error(e, &mut ctx))?;
        let main = ctx.global_object().get(js_string!("main"), &mut ctx).map_err(|e| js_error(e, &mut ctx))?;
        let main = main.as_callable().ok_or(ScriptError::NoMain)?;

        let config = JsValue::from_json(&self.input, &mut ctx).map_err(|e| js_error(e, &mut ctx))?;
        drop(self.input);
        let name = JsValue::from(JsString::from(self.profile_name.as_str()));
        let mut ret = main.call(&JsValue::undefined(), &[config, name], &mut ctx).map_err(|e| js_error(e, &mut ctx))?;

        // async function main() 返回 Promise
        if let Some(promise) = ret.as_object().and_then(|obj| JsPromise::from_object(obj).ok()) {
            ctx.run_jobs().map_err(|e| js_error(e, &mut ctx))?;
            ret = match promise.state() {
                PromiseState::Fulfilled(value) => value,
                PromiseState::Rejected(reason) => return Err(js_error(JsError::from_opaque(reason), &mut ctx)),
                PromiseState::Pending => {
                    return Err(ScriptError::Js("the promise returned by `main` never settled".into()));
                }
            };
        }

        match js_kind(&ret) {
            "object" => {}
            other => return Err(ScriptError::NotObject(other)),
        }
        let mut exporter = Exporter { keys: object_keys, budget: self.limits.max_io_bytes };
        let exported = exporter.value(&ret, 0, &mut ctx).map_err(|e| match e {
            ExportError::TooLarge => ScriptError::OutputTooLarge(self.limits.max_io_bytes),
            ExportError::TooDeep => ScriptError::Convert(format!(
                "the returned config is nested deeper than {MAX_DEPTH} levels (circular reference?)"
            )),
            ExportError::BigInt => ScriptError::Convert("BigInt values are not supported".into()),
            ExportError::Js(e) => js_error(e, &mut ctx),
        })?;
        match exported.map(yaml::from_json) {
            Some(Value::Mapping(map)) => Ok(map),
            // toJSON 可以把对象换成别的东西
            _ => Err(ScriptError::NotObject("a value whose toJSON() is not an object")),
        }
    }
}

fn original_object_keys(ctx: &mut Context) -> JsResult<JsObject> {
    let object = ctx.global_object().get(js_string!("Object"), ctx)?;
    let keys = object.as_object().map(|o| o.get(js_string!("keys"), ctx)).transpose()?;
    keys.and_then(|k| k.as_callable())
        .ok_or_else(|| boa_engine::JsNativeError::typ().with_message("Object.keys is missing").into())
}

fn js_error(err: JsError, ctx: &mut Context) -> ScriptError {
    // 抛出的 Error 对象转成 “TypeError: message” 的形式；其他值（包括引擎的限制错误）用默认格式
    let message = match err.try_native(ctx) {
        Ok(native) => native.to_string(),
        Err(_) => err.to_string(),
    };
    ScriptError::Js(message)
}

fn js_kind(value: &JsValue) -> &'static str {
    match value.variant() {
        JsVariant::Null => "null",
        JsVariant::Undefined => "undefined",
        JsVariant::Boolean(_) => "boolean",
        JsVariant::String(_) => "string",
        JsVariant::Float64(_) | JsVariant::Integer32(_) => "number",
        JsVariant::BigInt(_) => "bigint",
        JsVariant::Symbol(_) => "symbol",
        JsVariant::Object(obj) if obj.is_callable() => "function",
        JsVariant::Object(obj) if obj.is_array() => "array",
        JsVariant::Object(_) => "object",
    }
}

struct ByteCounter {
    written: usize,
    limit: usize,
}

impl io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.written += buf.len();
        if self.written > self.limit { Err(io::Error::other("size limit exceeded")) } else { Ok(buf.len()) }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ---- 导出 ----

enum ExportError {
    TooLarge,
    TooDeep,
    BigInt,
    Js(JsError),
}

impl From<JsError> for ExportError {
    fn from(e: JsError) -> Self {
        Self::Js(e)
    }
}

/// 按 `JSON.stringify` 的规则把 JS 值转成 JSON，限制深度和总大小。`budget` 是剩余的字节数（近似 JSON 长度）。
struct Exporter {
    keys: JsObject,
    budget: usize,
}

impl Exporter {
    fn charge(&mut self, bytes: usize) -> Result<(), ExportError> {
        self.budget = self.budget.checked_sub(bytes).ok_or(ExportError::TooLarge)?;
        Ok(())
    }

    /// `None` 是 `JSON.stringify` 会省略的值：undefined、函数、Symbol
    fn value(&mut self, value: &JsValue, depth: usize, ctx: &mut Context) -> Result<Option<Json>, ExportError> {
        let json = match value.variant() {
            JsVariant::Undefined | JsVariant::Symbol(_) => return Ok(None),
            JsVariant::Null => Json::Null,
            JsVariant::Boolean(b) => Json::Bool(b),
            JsVariant::Integer32(i) => Json::from(i),
            // NaN 和 Infinity 变成 null
            JsVariant::Float64(f) => serde_json::Number::from_f64(f).map_or(Json::Null, Json::Number),
            JsVariant::String(s) => Json::String(s.to_std_string_escaped()),
            JsVariant::BigInt(_) => return Err(ExportError::BigInt),
            JsVariant::Object(obj) => return self.object(&obj, depth, ctx),
        };
        self.charge(scalar_len(&json))?;
        Ok(Some(json))
    }

    fn object(&mut self, obj: &JsObject, depth: usize, ctx: &mut Context) -> Result<Option<Json>, ExportError> {
        if obj.is_callable() {
            return Ok(None);
        }
        if depth >= MAX_DEPTH {
            return Err(ExportError::TooDeep);
        }
        let to_json = obj.get(js_string!("toJSON"), ctx)?;
        if let Some(to_json) = to_json.as_callable() {
            let replaced = to_json.call(&JsValue::from(obj.clone()), &[JsValue::from(js_string!(""))], ctx)?;
            return self.value(&replaced, depth + 1, ctx);
        }

        self.charge(2)?;
        if obj.is_array() {
            let len = obj.get(js_string!("length"), ctx)?.to_length(ctx)?;
            let mut items = Vec::new();
            for i in 0..len {
                self.charge(1)?;
                let item = obj.get(i, ctx)?;
                let item = match self.value(&item, depth + 1, ctx)? {
                    Some(v) => v,
                    None => {
                        self.charge(4)?;
                        Json::Null
                    }
                };
                items.push(item);
            }
            return Ok(Some(Json::Array(items)));
        }

        let keys = self.keys.call(&JsValue::undefined(), &[JsValue::from(obj.clone())], ctx)?;
        let Some(keys) = keys.as_object() else { return Ok(Some(Json::Object(serde_json::Map::new()))) };
        let len = keys.get(js_string!("length"), ctx)?.to_length(ctx)?;
        let mut map = serde_json::Map::new();
        for i in 0..len {
            self.charge(1)?;
            let key = keys.get(i, ctx)?.to_string(ctx)?;
            let item = obj.get(key.clone(), ctx)?;
            if let Some(v) = self.value(&item, depth + 1, ctx)? {
                let key = key.to_std_string_escaped();
                self.charge(key.len() + 3)?;
                map.insert(key, v);
            }
        }
        Ok(Some(Json::Object(map)))
    }
}

fn scalar_len(json: &Json) -> usize {
    match json {
        Json::Null | Json::Bool(true) => 4,
        Json::Bool(false) => 5,
        Json::Number(n) => n.to_string().len(),
        Json::String(s) => s.len() + 2,
        Json::Array(_) | Json::Object(_) => 2,
    }
}

// ---- console ----

struct ConsoleBuf {
    logs: Vec<ChainLog>,
    bytes: usize,
    truncated: bool,
    max_entries: usize,
    max_bytes: usize,
}

impl ConsoleBuf {
    fn new(limits: &ScriptLimits) -> Self {
        Self {
            logs: Vec::new(),
            bytes: 0,
            truncated: false,
            max_entries: limits.max_console_entries,
            max_bytes: limits.max_console_bytes,
        }
    }

    fn remaining(&self) -> usize {
        if self.truncated { 0 } else { self.max_bytes.saturating_sub(self.bytes) }
    }

    fn push(&mut self, level: ChainLogLevel, message: String) {
        if self.truncated {
            return;
        }
        if self.logs.len() >= self.max_entries || message.len() > self.remaining() {
            self.overflow();
            return;
        }
        self.bytes += message.len();
        self.logs.push(ChainLog { level, message });
    }

    fn overflow(&mut self) {
        if !self.truncated {
            self.truncated = true;
            self.logs.push(ChainLog {
                level: ChainLogLevel::Warn,
                message: format!(
                    "console output truncated (limit: {} entries, {} bytes)",
                    self.max_entries, self.max_bytes
                ),
            });
        }
    }
}

fn lock(console: &Mutex<ConsoleBuf>) -> MutexGuard<'_, ConsoleBuf> {
    console.lock().unwrap_or_else(|e| e.into_inner())
}

/// 原生函数只能是函数指针，console 通过线程局部变量找到输出缓冲区
#[derive(Clone)]
struct Hook {
    console: Arc<Mutex<ConsoleBuf>>,
    keys: JsObject,
}

thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// 在 Context 销毁之前清掉线程局部变量里的 JsObject
struct HookGuard;

impl HookGuard {
    fn install(hook: Hook) -> Self {
        HOOK.with(|h| *h.borrow_mut() = Some(hook));
        Self
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        HOOK.with(|h| h.borrow_mut().take());
    }
}

fn register_console(ctx: &mut Context) -> JsResult<()> {
    let console = ObjectInitializer::new(ctx)
        .function(NativeFunction::from_fn_ptr(console_log), js_string!("log"), 0)
        .function(NativeFunction::from_fn_ptr(console_info), js_string!("info"), 0)
        .function(NativeFunction::from_fn_ptr(console_warn), js_string!("warn"), 0)
        .function(NativeFunction::from_fn_ptr(console_error), js_string!("error"), 0)
        .build();
    ctx.register_global_property(js_string!("console"), console, Attribute::WRITABLE | Attribute::CONFIGURABLE)
}

fn console_log(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    console_write(ChainLogLevel::Log, args, ctx)
}

fn console_info(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    console_write(ChainLogLevel::Info, args, ctx)
}

fn console_warn(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    console_write(ChainLogLevel::Warn, args, ctx)
}

fn console_error(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    console_write(ChainLogLevel::Error, args, ctx)
}

fn console_write(level: ChainLogLevel, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    // 先克隆出来再格式化：格式化可能调用用户的 getter，getter 里可能再调用 console
    let Some(hook) = HOOK.with(|h| h.borrow().clone()) else { return Ok(JsValue::undefined()) };
    let remaining = lock(&hook.console).remaining();
    if remaining == 0 {
        lock(&hook.console).overflow();
        return Ok(JsValue::undefined());
    }

    let mut exporter = Exporter { keys: hook.keys, budget: remaining };
    let mut parts = Vec::with_capacity(args.len());
    for arg in args {
        match format_arg(arg, &mut exporter, ctx) {
            Ok(part) => parts.push(part),
            Err(ExportError::Js(e)) => return Err(e),
            Err(_) => {
                lock(&hook.console).overflow();
                return Ok(JsValue::undefined());
            }
        }
    }
    lock(&hook.console).push(level, parts.join(" "));
    Ok(JsValue::undefined())
}

fn format_arg(arg: &JsValue, exporter: &mut Exporter, ctx: &mut Context) -> Result<String, ExportError> {
    match arg.variant() {
        JsVariant::String(s) => Ok(s.to_std_string_escaped()),
        JsVariant::Symbol(_) => Ok(arg.display().to_string()),
        JsVariant::Object(obj) if obj.is_callable() => Ok("[function]".into()),
        JsVariant::Object(_) => {
            // Error 的 message 不可枚举，导出成 JSON 会变成 {}
            if let Ok(native) = JsError::from_opaque(arg.clone()).try_native(ctx) {
                return Ok(native.to_string());
            }
            match exporter.value(arg, 0, ctx) {
                Ok(json) => Ok(json.map(|j| j.to_string()).unwrap_or_else(|| "undefined".into())),
                Err(ExportError::TooDeep | ExportError::BigInt) => Ok(arg.to_string(ctx)?.to_std_string_escaped()),
                Err(e) => Err(e),
            }
        }
        _ => Ok(arg.to_string(ctx)?.to_std_string_escaped()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse_mapping;

    fn run(code: &str, config: &str) -> ScriptRun {
        run_with(code, config, &ScriptLimits::default())
    }

    fn run_with(code: &str, config: &str, limits: &ScriptLimits) -> ScriptRun {
        run_script(code, &parse_mapping(config).unwrap(), "Demo", limits)
    }

    fn err(run: ScriptRun) -> ScriptError {
        run.result.expect_err("script should fail")
    }

    #[test]
    fn transforms_config() {
        let code = r#"
            function main(config, profileName) {
              config.rules.unshift("DOMAIN-SUFFIX,example.org,DIRECT");
              config["proxy-groups"][0].name = profileName + " group";
              config.big = 2 ** 40;
              config.half = 0.5;
              config.gone = undefined;
              config.nan = NaN;
              delete config.mode;
              return config;
            }
        "#;
        let out = run(code, "mode: rule\nport: 7890\nproxy-groups: [{name: a, type: select}]\nrules: ['MATCH,DIRECT']")
            .result
            .unwrap();
        let expected = parse_mapping(
            "port: 7890\nproxy-groups: [{name: Demo group, type: select}]\n\
             rules: ['DOMAIN-SUFFIX,example.org,DIRECT', 'MATCH,DIRECT']\nbig: 1099511627776\nhalf: 0.5\nnan: null",
        )
        .unwrap();
        assert_eq!(out, expected);
        // 键的顺序保持不变
        let keys: Vec<_> = out.keys().filter_map(Value::as_str).collect();
        assert_eq!(keys, ["port", "proxy-groups", "rules", "big", "half", "nan"]);
    }

    #[test]
    fn console_output() {
        let code = r#"
            function main(config) {
              console.log("a", 1, true, null, undefined, [1, "x"], { k: { v: 2 } });
              console.info(Symbol("s"));
              console.warn(function () {});
              console.error(new TypeError("bad"));
              return config;
            }
        "#;
        let run = run(code, "{}");
        assert!(run.result.is_ok());
        let logs: Vec<_> = run.logs.iter().map(|l| (l.level, l.message.as_str())).collect();
        assert_eq!(logs[0], (ChainLogLevel::Log, r#"a 1 true null undefined [1,"x"] {"k":{"v":2}}"#));
        assert_eq!(logs[1], (ChainLogLevel::Info, "Symbol(s)"));
        assert_eq!(logs[2], (ChainLogLevel::Warn, "[function]"));
        assert_eq!(logs[3].0, ChainLogLevel::Error);
        assert!(logs[3].1.starts_with("TypeError: bad"), "{}", logs[3].1);
    }

    #[test]
    fn console_flood_is_truncated() {
        let limits = ScriptLimits { max_console_entries: 10, max_console_bytes: 100, ..ScriptLimits::default() };
        let run1 =
            run_with("function main(c) { for (let i = 0; i < 1000; i++) console.log(i); return c; }", "{}", &limits);
        assert!(run1.result.is_ok());
        assert_eq!(run1.logs.len(), 11);
        assert_eq!(run1.logs[10].level, ChainLogLevel::Warn);

        let run2 =
            run_with("function main(c) { console.log('x'.repeat(200)); console.log('y'); return c; }", "{}", &limits);
        assert_eq!(run2.logs.len(), 1, "{:?}", run2.logs);
        assert_eq!(run2.logs[0].level, ChainLogLevel::Warn);
    }

    #[test]
    fn async_main() {
        let code = "async function main(c) { await null; c.done = true; return c; }";
        let out = run(code, "{}").result.unwrap();
        assert_eq!(out.get("done"), Some(&Value::Bool(true)));

        let code = "async function main(c) { throw new Error('nope'); }";
        assert!(matches!(err(run(code, "{}")), ScriptError::Js(m) if m.contains("nope")));
    }

    #[test]
    fn invalid_scripts() {
        assert_eq!(err(run("const x = 1;", "{}")), ScriptError::NoMain);
        assert_eq!(err(run("var main = 3;", "{}")), ScriptError::NoMain);
        assert!(matches!(err(run("function main( {", "{}")), ScriptError::Js(m) if m.contains("SyntaxError")));
        assert_eq!(err(run("function main(c) { return [c]; }", "{}")), ScriptError::NotObject("array"));
        assert_eq!(err(run("function main(c) {}", "{}")), ScriptError::NotObject("undefined"));
        assert_eq!(err(run("function main(c) { return main; }", "{}")), ScriptError::NotObject("function"));
        assert!(matches!(err(run("function main(c) { return { n: 1n }; }", "{}")), ScriptError::Convert(_)));
        assert!(
            matches!(err(run("function main(c) { throw 'boom'; }", "{}")), ScriptError::Js(m) if m.contains("boom"))
        );
    }

    #[test]
    fn pac_scripts() {
        let limits = ScriptLimits::default();
        assert_eq!(check_pac(crate::settings::DEFAULT_PAC, &limits), Ok(()));
        // 顶层代码可以调用 PAC 辅助函数，也可以重新声明它们
        let code = "var ip = myIpAddress().split('.'); let isInNet = 1; \
                    function shExpMatch() { return true; } \
                    function FindProxyForURL(url, host) { return 'DIRECT'; }";
        assert_eq!(check_pac(code, &limits), Ok(()));
        assert_eq!(check_pac("var FindProxyForURL = (u, h) => 'DIRECT';", &limits), Ok(()));

        assert_eq!(check_pac("function findProxyForURL() {}", &limits), Err(ScriptError::NoFindProxyForUrl));
        assert_eq!(check_pac("var FindProxyForURL = 'DIRECT';", &limits), Err(ScriptError::NoFindProxyForUrl));
        let e = check_pac("function FindProxyForURL(url, host) {", &limits).unwrap_err();
        assert!(matches!(e, ScriptError::Js(m) if m.contains("SyntaxError")));
        let e = check_pac("undefinedHelper(); function FindProxyForURL() {}", &limits).unwrap_err();
        assert!(matches!(e, ScriptError::Js(m) if m.contains("ReferenceError")));

        let limits = ScriptLimits { loop_iterations: 100_000, ..ScriptLimits::default() };
        let e = check_pac("while (true) {} function FindProxyForURL() {}", &limits).unwrap_err();
        assert!(matches!(e, ScriptError::Js(_)), "{e:?}");
    }

    #[test]
    fn overriding_builtins_does_not_affect_export() {
        let code = "function main(c) { Object.keys = () => []; JSON.stringify = null; c.x = 1; return c; }";
        let out = run(code, "a: 1").result.unwrap();
        assert_eq!(out, parse_mapping("a: 1\nx: 1").unwrap());
    }

    #[test]
    fn infinite_loop_hits_iteration_limit() {
        let limits = ScriptLimits { loop_iterations: 100_000, ..ScriptLimits::default() };
        let e = err(run_with("function main(c) { while (true) {} }", "{}", &limits));
        assert!(matches!(e, ScriptError::Js(_)), "{e:?}");
    }

    #[test]
    fn timeout() {
        // 迭代计数按调用帧统计，每次调用都不超过上限，只能靠超时
        let limits = ScriptLimits { timeout: Duration::from_millis(200), ..ScriptLimits::default() };
        let code = "function spin() { for (let i = 0; i < 1000000; i++) {} } \
                    function main(c) { for (let j = 0; j < 100; j++) spin(); return c; }";
        assert_eq!(err(run_with(code, "{}", &limits)), ScriptError::Timeout(Duration::from_millis(200)));
    }

    #[test]
    fn deep_recursion() {
        let e = err(run("function f(n) { return f(n + 1) + 1; } function main(c) { f(0); return c; }", "{}"));
        assert!(matches!(e, ScriptError::Js(_)), "{e:?}");
    }

    #[test]
    fn cyclic_and_deep_results() {
        let e = err(run("function main(c) { c.self = c; return c; }", "{}"));
        assert!(matches!(e, ScriptError::Convert(m) if m.contains("nested deeper")));

        let code = "function main(c) { let o = {}; for (let i = 0; i < 100000; i++) o = { o }; c.o = o; return c; }";
        assert!(matches!(err(run(code, "{}")), ScriptError::Convert(_)));

        // 共享子对象形成的指数级展开受大小上限约束
        let limits = ScriptLimits { max_io_bytes: 100_000, ..ScriptLimits::default() };
        let code =
            "function main(c) { let o = {}; for (let i = 0; i < 40; i++) o = { a: o, b: o }; c.o = o; return c; }";
        assert_eq!(err(run_with(code, "{}", &limits)), ScriptError::OutputTooLarge(100_000));
    }

    #[test]
    fn size_limits() {
        let limits = ScriptLimits { max_io_bytes: 1000, ..ScriptLimits::default() };
        let big = format!("rules: [{}]", vec!["'MATCH,DIRECT'"; 100].join(","));
        assert_eq!(err(run_with("function main(c) { return c; }", &big, &limits)), ScriptError::InputTooLarge(1000));

        let code = "function main(c) { c.s = 'x'.repeat(2000); return c; }";
        assert_eq!(err(run_with(code, "{}", &limits)), ScriptError::OutputTooLarge(1000));

        let code = "function main(c) { const a = []; a.length = 4294967295; c.a = a; return c; }";
        assert_eq!(err(run_with(code, "{}", &limits)), ScriptError::OutputTooLarge(1000));
    }

    #[test]
    fn to_json_and_holes() {
        let code = r#"
            function main(c) {
              c.date = new Date(0);
              c.custom = { toJSON() { return { replaced: true }; } };
              c.arr = [1, , undefined, () => 1];
              return c;
            }
        "#;
        let out = run(code, "{}").result.unwrap();
        assert_eq!(
            out,
            parse_mapping("date: '1970-01-01T00:00:00.000Z'\ncustom: {replaced: true}\narr: [1, null, null, null]")
                .unwrap()
        );
    }
}
