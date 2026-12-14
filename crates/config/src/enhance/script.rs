//! Script 增强：在 QuickJS（`rquickjs`）中执行用户的 `main(config, profileName)`（docs/04-config.md §6.3）。
//! 保存 PAC 脚本之前的检查也用同样的执行环境。
//!
//! 通过 QuickJS 的 interrupt handler 实现超时与迭代次数上限，超时后可立即中断脚本执行；
//! 返回值由这里的导出器按 `JSON.stringify` 规则转换，限制嵌套深度和总大小。

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rquickjs::function::Rest;
use rquickjs::object::Property;
use rquickjs::{
    CatchResultExt as _, CaughtError, Context, Ctx, Error as JsError, Exception, Function, Object, Runtime, Type,
    Value as JsValue,
};
use serde_json::Value as Json;
use serde_yaml_ng::{Mapping, Value};

use super::{ChainLog, ChainLogLevel};
use crate::yaml;

/// 返回值的最大嵌套深度，同时用来发现循环引用
const MAX_DEPTH: usize = 64;
/// QuickJS 运行时内存上限（字节）
const MEMORY_LIMIT_BYTES: usize = 128 << 20;
/// 将 `loop_iterations` 换算为 QuickJS interrupt handler 回调次数上限的除数
const INTERRUPT_TICK_DIVISOR: u64 = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptLimits {
    /// 循环迭代上限（QuickJS 中按 interrupt handler 计数换算）
    pub loop_iterations: u64,
    /// 调用深度上限
    pub recursion: usize,
    /// JS 栈大小上限（字节）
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
    let mut json_bytes = Vec::new();
    {
        let mut writer = LimitedWriter { buf: &mut json_bytes, limit: limits.max_io_bytes };
        if serde_json::to_writer(&mut writer, &input).is_err() {
            return Err(ScriptError::InputTooLarge(limits.max_io_bytes));
        }
    }

    let (runtime, timed_out) = limited_runtime(limits)?;
    let context = Context::full(&runtime).map_err(|e| ScriptError::Js(e.to_string()))?;

    context.with(|ctx| {
        register_console(&ctx, console.clone()).map_err(|e| caught_error(e, &timed_out, limits.timeout))?;

        ctx.eval::<(), _>(code).catch(&ctx).map_err(|e| caught_error(e, &timed_out, limits.timeout))?;

        let main_val: JsValue =
            ctx.globals().get("main").catch(&ctx).map_err(|e| caught_error(e, &timed_out, limits.timeout))?;
        let main = main_val.into_function().ok_or(ScriptError::NoMain)?;

        let config_val =
            ctx.json_parse(json_bytes).catch(&ctx).map_err(|e| caught_error(e, &timed_out, limits.timeout))?;
        let mut ret: JsValue = main
            .call((config_val, profile_name))
            .catch(&ctx)
            .map_err(|e| caught_error(e, &timed_out, limits.timeout))?;

        // async function main() 返回 Promise
        if let Some(promise) = ret.as_promise().cloned() {
            ret = match promise.finish::<JsValue>() {
                Ok(value) => value,
                Err(JsError::WouldBlock) => {
                    return Err(ScriptError::Js("the promise returned by `main` never settled".into()));
                }
                Err(e) => {
                    let err = CaughtError::from_error(&ctx, e);
                    return Err(caught_error(err, &timed_out, limits.timeout));
                }
            };
        }

        match js_kind(&ret) {
            "object" => {}
            other => return Err(ScriptError::NotObject(other)),
        }
        let mut exporter = Exporter { budget: limits.max_io_bytes };
        let exported = exporter.value(&ret, 0, &ctx).map_err(|e| match e {
            ExportError::TooLarge => ScriptError::OutputTooLarge(limits.max_io_bytes),
            ExportError::TooDeep => ScriptError::Convert(format!(
                "the returned config is nested deeper than {MAX_DEPTH} levels (circular reference?)"
            )),
            ExportError::BigInt => ScriptError::Convert("BigInt values are not supported".into()),
            ExportError::Js(e) => caught_error(e, &timed_out, limits.timeout),
        })?;
        match exported.map(yaml::from_json) {
            Some(Value::Mapping(map)) => Ok(map),
            // toJSON 可以把对象换成别的东西
            _ => Err(ScriptError::NotObject("a value whose toJSON() is not an object")),
        }
    })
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
    let (runtime, timed_out) = limited_runtime(limits)?;
    let context = Context::full(&runtime).map_err(|e| ScriptError::Js(e.to_string()))?;

    context.with(|ctx| {
        ctx.eval::<(), _>(PAC_STUBS).catch(&ctx).map_err(|e| caught_error(e, &timed_out, limits.timeout))?;
        ctx.eval::<(), _>(code).catch(&ctx).map_err(|e| caught_error(e, &timed_out, limits.timeout))?;
        let find: JsValue = ctx
            .globals()
            .get("FindProxyForURL")
            .catch(&ctx)
            .map_err(|e| caught_error(e, &timed_out, limits.timeout))?;
        find.into_function().map(drop).ok_or(ScriptError::NoFindProxyForUrl)
    })
}

fn limited_runtime(limits: &ScriptLimits) -> Result<(Runtime, Arc<AtomicBool>), ScriptError> {
    let runtime = Runtime::new().map_err(|e| ScriptError::Js(e.to_string()))?;
    runtime.set_memory_limit(MEMORY_LIMIT_BYTES);
    // 保证 QuickJS 栈上限不超过当前线程安全范围，无限递归时由引擎抛出栈溢出而非进程崩溃
    runtime.set_max_stack_size(limits.stack_size.min(512 * 1024));

    let deadline = Instant::now() + limits.timeout;
    let timed_out = Arc::new(AtomicBool::new(false));
    let timed_out_flag = timed_out.clone();
    let max_ticks = (limits.loop_iterations / INTERRUPT_TICK_DIVISOR).max(1);
    let ticks = AtomicU64::new(0);

    runtime.set_interrupt_handler(Some(Box::new(move || {
        if Instant::now() >= deadline {
            timed_out_flag.store(true, Ordering::Release);
            return true;
        }
        ticks.fetch_add(1, Ordering::Relaxed) >= max_ticks
    })));
    Ok((runtime, timed_out))
}

fn format_exception(exc: &Exception<'_>) -> String {
    let obj = exc.as_object();
    let name = obj
        .get::<_, JsValue>("name")
        .ok()
        .and_then(|v| if v.is_undefined() { None } else { js_to_string(&v).ok() })
        .unwrap_or_else(|| "Error".into());
    let message = exc.message().unwrap_or_default();
    if message.is_empty() { name } else { format!("{name}: {message}") }
}

fn caught_error(err: CaughtError<'_>, timed_out: &AtomicBool, timeout: Duration) -> ScriptError {
    if timed_out.load(Ordering::Acquire) {
        return ScriptError::Timeout(timeout);
    }
    let message = match err {
        CaughtError::Exception(exc) => format_exception(&exc),
        CaughtError::Value(val) => js_to_string(&val).unwrap_or_else(|_| format!("{val:?}")),
        CaughtError::Error(e) => e.to_string(),
    };
    ScriptError::Js(message)
}

fn js_to_string(value: &JsValue<'_>) -> Result<String, JsError> {
    if value.type_of() == Type::Symbol {
        let desc = value
            .as_symbol()
            .and_then(|s| s.description().ok())
            .and_then(|v| v.as_string().and_then(|s| s.to_string().ok()))
            .unwrap_or_default();
        return Ok(format!("Symbol({desc})"));
    }
    if let Some(s) = value.as_string() {
        return s.to_string();
    }
    let coerced: rquickjs::Coerced<String> = rquickjs::FromJs::from_js(value.ctx(), value.clone())?;
    Ok(coerced.0)
}

fn js_kind(value: &JsValue<'_>) -> &'static str {
    match value.type_of() {
        Type::Null => "null",
        Type::Undefined | Type::Uninitialized => "undefined",
        Type::Bool => "boolean",
        Type::String => "string",
        Type::Int | Type::Float => "number",
        Type::BigInt => "bigint",
        Type::Symbol => "symbol",
        Type::Function | Type::Constructor => "function",
        Type::Array => "array",
        Type::Object | Type::Promise | Type::Proxy | Type::Exception | Type::Module | Type::Unknown => "object",
    }
}

struct LimitedWriter<'a> {
    buf: &'a mut Vec<u8>,
    limit: usize,
}

impl io::Write for LimitedWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(buf.len()) > self.limit {
            return Err(io::Error::other("size limit exceeded"));
        }
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ---- 导出 ----

enum ExportError<'js> {
    TooLarge,
    TooDeep,
    BigInt,
    Js(CaughtError<'js>),
}

/// 按 `JSON.stringify` 的规则把 JS 值转成 JSON，限制深度和总大小。`budget` 是剩余的字节数（近似 JSON 长度）。
struct Exporter {
    budget: usize,
}

impl Exporter {
    fn charge<'js>(&mut self, bytes: usize) -> Result<(), ExportError<'js>> {
        self.budget = self.budget.checked_sub(bytes).ok_or(ExportError::TooLarge)?;
        Ok(())
    }

    /// `None` 是 `JSON.stringify` 会省略的值：undefined、函数、Symbol
    fn value<'js>(
        &mut self,
        value: &JsValue<'js>,
        depth: usize,
        ctx: &Ctx<'js>,
    ) -> Result<Option<Json>, ExportError<'js>> {
        let json = match value.type_of() {
            Type::Undefined | Type::Uninitialized | Type::Symbol | Type::Function | Type::Constructor => {
                return Ok(None);
            }
            Type::Null => Json::Null,
            Type::Bool => Json::Bool(value.as_bool().unwrap_or(false)),
            Type::Int => Json::from(value.as_int().unwrap_or(0)),
            // NaN 和 Infinity 变成 null
            Type::Float => {
                let f = value.as_float().unwrap_or(f64::NAN);
                serde_json::Number::from_f64(f).map_or(Json::Null, Json::Number)
            }
            Type::String => {
                let s = value.as_string().map(|s| s.to_string()).transpose().catch(ctx).map_err(ExportError::Js)?;
                Json::String(s.unwrap_or_default())
            }
            Type::BigInt => return Err(ExportError::BigInt),
            Type::Array | Type::Object | Type::Promise | Type::Proxy | Type::Exception => {
                let Some(obj) = value.as_object() else { return Ok(None) };
                return self.object(obj, depth, ctx);
            }
            Type::Module | Type::Unknown => return Ok(None),
        };
        self.charge(scalar_len(&json))?;
        Ok(Some(json))
    }

    fn object<'js>(
        &mut self,
        obj: &Object<'js>,
        depth: usize,
        ctx: &Ctx<'js>,
    ) -> Result<Option<Json>, ExportError<'js>> {
        if obj.as_function().is_some() {
            return Ok(None);
        }
        if depth >= MAX_DEPTH {
            return Err(ExportError::TooDeep);
        }
        let to_json: JsValue = obj.get("toJSON").catch(ctx).map_err(ExportError::Js)?;
        if let Some(to_json) = to_json.into_function() {
            let replaced: JsValue =
                to_json.call((rquickjs::function::This(obj.clone()), "")).catch(ctx).map_err(ExportError::Js)?;
            return self.value(&replaced, depth + 1, ctx);
        }

        self.charge(2)?;
        if obj.is_array() {
            let len: u64 = obj
                .get::<_, JsValue>("length")
                .catch(ctx)
                .map_err(ExportError::Js)?
                .as_number()
                .map(|n| if n.is_finite() && n > 0.0 { n.trunc() as u64 } else { 0 })
                .unwrap_or(0);
            let mut items = Vec::new();
            for i in 0..len {
                self.charge(1)?;
                let item: JsValue = obj.get(i as u32).catch(ctx).map_err(ExportError::Js)?;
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

        let mut map = serde_json::Map::new();
        for key in obj.keys::<String>() {
            self.charge(1)?;
            let key = key.catch(ctx).map_err(ExportError::Js)?;
            let item: JsValue = obj.get(key.as_str()).catch(ctx).map_err(ExportError::Js)?;
            if let Some(v) = self.value(&item, depth + 1, ctx)? {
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

fn register_console<'js>(ctx: &Ctx<'js>, console_buf: Arc<Mutex<ConsoleBuf>>) -> Result<(), CaughtError<'js>> {
    let console = Object::new(ctx.clone()).catch(ctx)?;
    for (name, level) in [
        ("log", ChainLogLevel::Log),
        ("info", ChainLogLevel::Info),
        ("warn", ChainLogLevel::Warn),
        ("error", ChainLogLevel::Error),
    ] {
        let buf = console_buf.clone();
        let func = Function::new(ctx.clone(), move |ctx: Ctx<'js>, args: Rest<JsValue<'js>>| {
            console_write(level, &args.0, &buf, &ctx)
        })
        .catch(ctx)?;
        console.set(name, func).catch(ctx)?;
    }
    ctx.globals().prop("console", Property::from(console).writable().configurable()).catch(ctx)?;
    Ok(())
}

fn console_write<'js>(
    level: ChainLogLevel,
    args: &[JsValue<'js>],
    console: &Arc<Mutex<ConsoleBuf>>,
    ctx: &Ctx<'js>,
) -> rquickjs::Result<()> {
    let remaining = lock(console).remaining();
    if remaining == 0 {
        lock(console).overflow();
        return Ok(());
    }

    let mut exporter = Exporter { budget: remaining };
    let mut parts = Vec::with_capacity(args.len());
    for arg in args {
        match format_arg(arg, &mut exporter, ctx) {
            Ok(part) => parts.push(part),
            Err(ExportError::Js(err)) => return Err(err.throw(ctx)),
            Err(_) => {
                lock(console).overflow();
                return Ok(());
            }
        }
    }
    lock(console).push(level, parts.join(" "));
    Ok(())
}

fn format_arg<'js>(arg: &JsValue<'js>, exporter: &mut Exporter, ctx: &Ctx<'js>) -> Result<String, ExportError<'js>> {
    match arg.type_of() {
        Type::String => {
            let s = arg.as_string().map(|s| s.to_string()).transpose().catch(ctx).map_err(ExportError::Js)?;
            Ok(s.unwrap_or_default())
        }
        Type::Symbol => js_to_string(arg).catch(ctx).map_err(ExportError::Js),
        Type::Function | Type::Constructor => Ok("[function]".into()),
        Type::Exception => Ok(arg.as_exception().map(format_exception).unwrap_or_else(|| "Error".into())),
        Type::Object | Type::Array | Type::Promise | Type::Proxy => {
            // Error 的 message 不可枚举，导出成 JSON 会变成 {}
            if let Some(exc) = arg.as_object().and_then(|o| Exception::from_object(o.clone())) {
                return Ok(format_exception(&exc));
            }
            match exporter.value(arg, 0, ctx) {
                Ok(json) => Ok(json.map(|j| j.to_string()).unwrap_or_else(|| "undefined".into())),
                Err(ExportError::TooDeep | ExportError::BigInt) => {
                    js_to_string(arg).catch(ctx).map_err(ExportError::Js)
                }
                Err(e) => Err(e),
            }
        }
        _ => js_to_string(arg).catch(ctx).map_err(ExportError::Js),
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
