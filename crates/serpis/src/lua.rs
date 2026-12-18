//! Lua configuration and extensions.
//!
//! `~/.config/serpis/init.lua` (plus modules under `lua/`), then every extension in
//! `extensions/` (`name.lua` or `name/init.lua`), run in a LuaJIT state with a `serpis` table
//! that exposes the editor API: commands, keymaps, hooks, variables, buffers, windows, chats,
//! agent tools. Everything Lua registers is owned by `lua`, so a reload removes it exactly
//! before the files run again in a fresh state. Edits are picked up automatically.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use futures::FutureExt;
use mlua::{Function, Lua, LuaSerdeExt, Table, Value as LuaValue};
use serde_json::{Value, json};

use crate::editor::{Args, Editor, buffer_id_from_u64, buffer_id_to_u64};

pub const OWNER: &str = "lua";

pub const DEFAULT_INIT: &str = r#"-- Serpis configuration. Changes apply on M-x reload-config, or as soon as they are saved with
-- serpis.var.set("config-auto-reload", true).
-- Everything here uses the same API as the built-in packages: see `describe-command`,
-- `describe-keymap` and `describe-variable` (M-x) to explore.

-- Keybinding scheme: "regular" (default), "emacs" or "vim".
-- serpis.keys.scheme("vim")

-- Default model and thinking level for new chats ("provider/model-id").
-- serpis.var.set("agent-model", "anthropic/claude-sonnet-5-5")
-- serpis.var.set("agent-thinking", "medium")

-- Bind keys in any keymap: "global", a major mode ("chat", "terminal", "text"),
-- a minor mode ("vim-normal", "vim-insert") or "<minor>:<major>" ("vim-normal:chat").
serpis.keymap.set("global", "s-k", function()
  serpis.message("Hello from init.lua — edit me with s-, (open-config)")
end)

-- Define commands (they show up in M-x).
serpis.command.define("insert-date", function()
  serpis.buffer.insert(os.date("%Y-%m-%d"))
end, "Insert today's date.")

-- Chats run in this machine's node, which loads this file too (serpis.where is "node" there):
-- agent tools and chat hooks below take effect there; keys and commands, in the window.

-- Give the agent a new tool, written in Lua.
serpis.agent.tool({
  name = "current_time",
  description = "Return the current local date and time.",
  parameters = { type = "object", properties = {} },
  execute = function(args)
    return os.date("%Y-%m-%d %H:%M:%S")
  end,
})

-- React to editor events.
serpis.hook.add("agent-finished", function()
  -- serpis.message("Agent finished")
end)

-- Guard tool calls: return { block = "reason" } to refuse, or { args = {...} } to rewrite.
serpis.hook.add("before-tool-call", function(e)
  if e.name == "bash" and e.args.command and e.args.command:match("rm %-rf /") then
    return { block = "Refusing to run rm -rf /" }
  end
end)
"#;

thread_local! {
    static CURRENT: Cell<*mut Editor> = const { Cell::new(std::ptr::null_mut()) };
    static ANON: Cell<u64> = const { Cell::new(0) };
}

/// Run `f` with the editor pointer published for Lua API functions.
pub fn with_editor_ptr<R>(ed: &mut Editor, f: impl FnOnce() -> R) -> R {
    let prev = CURRENT.with(|c| c.replace(ed as *mut Editor));
    let r = f();
    CURRENT.with(|c| c.set(prev));
    r
}

/// Access the editor from inside a Lua callback.
fn ed<R>(f: impl FnOnce(&mut Editor) -> R) -> mlua::Result<R> {
    let p = CURRENT.with(Cell::get);
    if p.is_null() {
        return Err(mlua::Error::runtime("serpis API used outside of an editor callback"));
    }
    // SAFETY: the pointer is set by `with_editor_ptr` from a live `&mut Editor` whose
    // borrow is suspended for the duration of the Lua call (single-threaded UI).
    Ok(f(unsafe { &mut *p }))
}

pub struct LuaRuntime {
    pub lua: Lua,
    /// Previous states stay alive so stale callbacks (timers, scripts) never touch a
    /// destroyed Lua; their registrations were already removed by `remove_owner`.
    retired: Vec<Lua>,
    rx: mpsc::Receiver<()>,
    _watcher: Option<notify::RecommendedWatcher>,
    changed_at: Option<Instant>,
    /// Content hash of the config's .lua files when last loaded.
    stamp: u64,
}

/// Hash of every .lua file under the config dir (paths and contents).
fn config_stamp(dir: &std::path::Path) -> u64 {
    use std::hash::{Hash, Hasher};
    fn walk(d: &std::path::Path, h: &mut std::collections::hash_map::DefaultHasher) {
        let mut entries: Vec<_> = std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(&p, h);
            } else if p.extension().is_some_and(|e| e == "lua") {
                p.hash(h);
                std::fs::read(&p).unwrap_or_default().hash(h);
            }
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    walk(dir, &mut h);
    h.finish()
}

/// JSON → Lua, with null as nil: `if info.session then` must not see a truthy null value.
pub fn lua_of<T: serde::Serialize + ?Sized>(lua: &Lua, v: &T) -> mlua::Result<LuaValue> {
    lua.to_value_with(v, mlua::SerializeOptions::new().serialize_none_to_null(false).serialize_unit_to_null(false))
}

/// Lua → JSON. LuaJIT numbers are all floats; whole ones become JSON integers again, so
/// settings that are read as integers (`sidebar-recent-sessions = 0`) work from Lua.
pub fn json_of(lua: &Lua, v: LuaValue) -> mlua::Result<Value> {
    fn integral(v: Value) -> Value {
        match v {
            Value::Number(n) => match n.as_f64() {
                Some(f) if f.fract() == 0.0 && f.abs() < 9.0e15 && !n.is_i64() && !n.is_u64() => {
                    if f >= 0.0 { json!(f as u64) } else { json!(f as i64) }
                }
                _ => Value::Number(n),
            },
            Value::Array(a) => Value::Array(a.into_iter().map(integral).collect()),
            Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, integral(v))).collect()),
            other => other,
        }
    }
    Ok(integral(lua.from_value::<Value>(v)?))
}

/// Call a Lua function with the editor published, converting JSON args and result.
/// `lua` must be the state that owns `f`.
pub fn call(ed: &mut Editor, lua: &Lua, f: &Function, arg: &Value) -> Option<Value> {
    call_with(ed, lua, f, std::slice::from_ref(arg))
}

/// [`call`] with several arguments.
pub fn call_with(ed: &mut Editor, lua: &Lua, f: &Function, args: &[Value]) -> Option<Value> {
    let result = with_editor_ptr(ed, || -> mlua::Result<Value> {
        let a = args.iter().map(|v| lua_of(lua, v)).collect::<mlua::Result<mlua::MultiValue>>()?;
        let r: LuaValue = f.call(a)?;
        Ok(match r {
            LuaValue::Nil => Value::Null,
            other => json_of(lua, other).unwrap_or(Value::Null),
        })
    });
    match result {
        Ok(v) => (!v.is_null()).then_some(v),
        Err(e) => {
            ed.error(format!("lua: {e}"));
            None
        }
    }
}

/// A Lua picker's `preview(value)`, read: a buffer (`{buffer = id}`), text (`{title?, lines}`,
/// `{title?, text}`, a list of lines or a string), or nothing (nil).
fn preview_of(ed: &mut Editor, lua: &Lua, f: &Function, value: &str) -> Option<crate::minibuffer::Preview> {
    use crate::minibuffer::Preview;
    let v = call(ed, lua, f, &json!(value))?;
    let lines_of = |v: &Value| -> Option<Vec<String>> {
        match v {
            Value::String(t) => Some(t.lines().map(str::to_string).collect()),
            Value::Array(a) => Some(a.iter().map(|l| l.as_str().map(str::to_string).unwrap_or_else(|| l.to_string())).collect()),
            _ => None,
        }
    };
    // Lua's numbers may arrive as floats.
    if let Some(id) = v.get("buffer").and_then(|b| b.as_u64().or_else(|| b.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))) {
        let id = crate::editor::buffer_id_from_u64(id);
        return ed.buffers.contains_key(id).then_some(Preview::Buffer(id));
    }
    let title = v.get("title").and_then(Value::as_str).unwrap_or_default().to_string();
    let lines = match &v {
        Value::Object(o) => o.get("lines").or_else(|| o.get("text")).and_then(lines_of)?,
        other => lines_of(other)?,
    };
    Some(Preview::Text { title, lines })
}

fn anon_command(ed: &mut Editor, lua: &Lua, f: Function) -> String {
    let n = ANON.with(|c| {
        c.set(c.get() + 1);
        c.get()
    });
    let name = format!("lua-anonymous-{n}");
    define_lua_command(ed, lua, &name, f, "Anonymous Lua command.");
    name
}

fn define_lua_command(ed: &mut Editor, lua: &Lua, name: &str, f: Function, doc: &str) {
    let lua = lua.clone();
    ed.define_command(name, doc, OWNER, move |ed, a: &Args| {
        let arg = json!({"prefix": a.prefix, "params": a.params, "keys": crate::keys::format_seq(&a.keys)});
        call(ed, &lua, &f, &arg);
        Ok(())
    });
}

/// An agent tool implemented by a Lua function (run on the UI thread).
struct LuaTool {
    name: String,
    description: String,
    parameters: Value,
    main: crate::editor::MainSender,
}

impl serpis_agent::AgentTool for LuaTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> String {
        self.description.clone()
    }
    fn parameters(&self) -> Value {
        self.parameters.clone()
    }
    fn prompt_snippet(&self) -> Option<String> {
        Some(self.description.lines().next().unwrap_or("").to_string())
    }
    fn execute(&self, _id: String, args: Value, _ctx: serpis_agent::ToolContext) -> futures::future::BoxFuture<'static, anyhow::Result<serpis_agent::ToolResult>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let name = self.name.clone();
        self.main.send(move |ed| {
            let lua = ed.lua.as_ref().map(|l| l.lua.clone());
            let f = lua.as_ref().and_then(|l| {
                let tools: Table = l.named_registry_value("serpis_tools").ok()?;
                tools.get::<Function>(name.as_str()).ok()
            });
            let r = match (f, lua) {
                (Some(f), Some(lua)) => call(ed, &lua, &f, &args),
                _ => Some(json!({"text": format!("Lua tool {name} is no longer defined"), "is_error": true})),
            };
            let _ = tx.send(r);
        });
        async move {
            let r = rx.await.map_err(|_| anyhow::anyhow!("tool cancelled"))?;
            Ok(match r {
                Some(Value::String(s)) => serpis_agent::ToolResult::text(s),
                Some(Value::Object(o)) => {
                    let text = o.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                    let mut r = serpis_agent::ToolResult::text(text);
                    r.is_error = o.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                    r
                }
                Some(other) => serpis_agent::ToolResult::text(other.to_string()),
                None => serpis_agent::ToolResult::text("(no output)"),
            })
        }
        .boxed()
    }
}

pub(crate) fn api(lua: &Lua) -> mlua::Result<Table> {
    let s = lua.create_table()?;
    s.set("version", env!("CARGO_PKG_VERSION"))?;
    s.set("config_dir", crate::config_dir().to_string_lossy().into_owned())?;
    s.set("where", "window")?;
    s.set("log", serpis_node::logs::lua_api(lua)?)?;
    // serpis.diff.*: the diff page (see extend::LUA_API).
    let diff = lua.create_table()?;
    let page = |id: Option<u64>| -> mlua::Result<crate::buffer::BufferId> {
        ed(|e| crate::diff::page(e, id.map(buffer_id_from_u64)).map_err(|err| mlua::Error::runtime(format!("{err:#}"))))?
    };
    diff.set("open", lua.create_function(|_, opts: Option<Table>| {
        let dir: Option<String> = opts.as_ref().and_then(|o| o.get("dir").ok());
        let source: Option<String> = opts.as_ref().and_then(|o| o.get("source").ok());
        let machine: Option<String> = opts.as_ref().and_then(|o| o.get("machine").ok());
        ed(|e| {
            let spec = match source.as_deref() {
                Some(s) => Some(crate::diff::view::parse_source(s).ok_or_else(|| mlua::Error::runtime(format!("{s:?} isn't something to compare")))?),
                None => None,
            };
            let cur = e.current_buffer();
            let machine = machine.or_else(|| e.buffer_machine(cur));
            let dir = dir.map(|d| crate::expand_home(&d).to_string_lossy().into_owned()).or_else(|| e.buffer_directory(cur).map(|d| d.to_string_lossy().into_owned())).unwrap_or_else(|| e.cwd.to_string_lossy().into_owned());
            let target = e.meta(cur).is_some_and(|m| m.major == "chat" || m.major == "terminal").then_some(cur);
            Ok(buffer_id_to_u64(crate::diff::open(e, machine, dir, spec, target)))
        })?
    })?)?;
    diff.set("info", lua.create_function(move |lua, id: Option<u64>| {
        let id = page(id)?;
        let v = ed(|e| e.with_buffer_as::<crate::diff::view::DiffBuffer, _>(id, |b, _| crate::diff::info(b)))?;
        lua_of(lua, &v)
    })?)?;
    diff.set("files", lua.create_function(move |lua, id: Option<u64>| {
        let id = page(id)?;
        let v = ed(|e| e.with_buffer_as::<crate::diff::view::DiffBuffer, _>(id, |b, _| crate::diff::files_json(b)))?;
        lua_of(lua, &v)
    })?)?;
    diff.set("comments", lua.create_function(move |lua, id: Option<u64>| {
        let id = page(id)?;
        let v = ed(|e| e.with_buffer_as::<crate::diff::view::DiffBuffer, _>(id, |b, _| b.review.comments.iter().map(crate::diff::review::to_json).collect::<Vec<_>>()))?;
        lua_of(lua, &v)
    })?)?;
    diff.set("comment", lua.create_function(move |lua, (spec, id): (LuaValue, Option<u64>)| {
        let id = page(id)?;
        let spec: Value = lua.from_value(spec)?;
        ed(|e| crate::diff::add_comment(e, id, &spec).map_err(|err| mlua::Error::runtime(format!("{err:#}"))))?
    })?)?;
    diff.set("clear_comments", lua.create_function(move |_, id: Option<u64>| {
        let id = page(id)?;
        ed(|e| e.with_buffer_as::<crate::diff::view::DiffBuffer, _>(id, |b, e| b.clear_comments(e)))
    })?)?;
    s.set("diff", diff)?;

    s.set("message", lua.create_function(|_, msg: String| ed(|e| e.message(msg)))?)?;
    s.set("error", lua.create_function(|_, msg: String| ed(|e| e.error(msg)))?)?;
    s.set("notify", lua.create_function(|_, (title, body, opts): (String, Option<String>, Option<Table>)| {
        let buffer: Option<u64> = opts.as_ref().and_then(|o| o.get("buffer").ok());
        ed(|e| crate::notify::send(e, title, body.unwrap_or_default(), "script", buffer.map(buffer_id_from_u64)))
    })?)?;
    s.set("reload", lua.create_function(|_, ()| ed(|e| e.call("reload-config")))?)?;
    s.set(
        "schedule",
        lua.create_function(|lua, f: Function| {
            ed(|e| {
                let ptr = SendPtr(Box::new((lua.clone(), f)));
                e.main_sender().send(move |e| {
                    let ptr = ptr;
                    let (lua, f) = *ptr.0;
                    call(e, &lua, &f, &Value::Null);
                });
            })
        })?,
    )?;

    // Commands.
    let cmd = lua.create_table()?;
    cmd.set(
        "define",
        lua.create_function(|lua, (name, f, doc): (String, Function, Option<String>)| ed(|e| define_lua_command(e, lua, &name, f, doc.as_deref().unwrap_or(""))))?,
    )?;
    cmd.set(
        "run",
        lua.create_function(|lua, (name, params): (String, mlua::Variadic<LuaValue>)| {
            let params: Vec<Value> = params.into_iter().map(|v| json_of(lua, v).unwrap_or(Value::Null)).collect();
            ed(|e| {
                let args = Args { params, ..Default::default() };
                e.run_command(&name, &args).map_err(|err| mlua::Error::runtime(format!("{err:#}")))
            })?
        })?,
    )?;
    cmd.set(
        "list",
        lua.create_function(|_, ()| ed(|e| {
            let mut v: Vec<String> = e.commands.keys().cloned().collect();
            v.sort();
            v
        }))?,
    )?;
    s.set("command", cmd)?;

    // Keymaps.
    let km = lua.create_table()?;
    km.set(
        "set",
        lua.create_function(|lua, (map, keys, target): (String, String, LuaValue)| {
            ed(|e| {
                let name = match target {
                    LuaValue::String(s) => s.to_string_lossy().to_string(),
                    LuaValue::Function(f) => anon_command(e, lua, f),
                    _ => return Err(mlua::Error::runtime("keymap.set: target must be a command name or function")),
                };
                e.bind(&map, &keys, &name, OWNER);
                Ok(())
            })?
        })?,
    )?;
    km.set("unset", lua.create_function(|_, (map, keys): (String, String)| ed(|e| e.unbind(&map, &keys)))?)?;
    km.set(
        "list",
        lua.create_function(|lua, map: String| {
            let pairs = ed(|e| e.keymap(&map).map(|m| m.flatten()).unwrap_or_default())?;
            let t = lua.create_table()?;
            for (k, c) in pairs {
                t.set(k, c)?;
            }
            Ok(t)
        })?,
    )?;
    s.set("keymap", km)?;

    // Hooks.
    let hk = lua.create_table()?;
    hk.set(
        "add",
        lua.create_function(|lua, (name, f): (String, Function)| {
            let lua = lua.clone();
            ed(|e| e.add_hook(&name, OWNER, move |ed, payload| call(ed, &lua, &f, payload)))
        })?,
    )?;
    hk.set("run", lua.create_function(|lua, (name, payload): (String, Option<LuaValue>)| {
        let p: Value = payload.map(|v| json_of(lua, v).unwrap_or(Value::Null)).unwrap_or(Value::Null);
        ed(|e| { e.run_hook(&name, &p); })
    })?)?;
    s.set("hook", hk)?;

    // Variables.
    let var = lua.create_table()?;
    var.set(
        "set",
        lua.create_function(|lua, (name, v): (String, LuaValue)| {
            if v.is_nil() {
                return ed(|e| e.reset_var(&name));
            }
            let v: Value = json_of(lua, v)?;
            ed(|e| e.set_var(&name, v))
        })?,
    )?;
    var.set("reset", lua.create_function(|_, name: String| ed(|e| e.reset_var(&name)))?)?;
    var.set(
        "info",
        lua.create_function(|lua, name: String| {
            let info = ed(|e| e.vars.get(&name).map(|v| json!({"value": e.var(&name), "default": v.default, "origin": v.origin.as_str(), "doc": v.doc, "defined": v.defined})))?;
            info.map(|i| lua_of(lua, &i)).transpose().map(|i| i.unwrap_or(LuaValue::Nil))
        })?,
    )?;
    var.set(
        "get",
        lua.create_function(|lua, name: String| {
            let v = ed(|e| e.var(&name).cloned())?;
            match v {
                Some(v) => lua_of(lua, &v),
                None => Ok(LuaValue::Nil),
            }
        })?,
    )?;
    var.set(
        "define",
        lua.create_function(|lua, (name, v, doc): (String, LuaValue, Option<String>)| {
            let v: Value = json_of(lua, v)?;
            ed(|e| {
                e.defvar(&name, v, doc.as_deref().unwrap_or(""));
                e.lua_vars.insert(name);
            })
        })?,
    )?;
    s.set("var", var)?;

    // Buffers.
    let buf = lua.create_table()?;
    buf.set("current", lua.create_function(|_, ()| ed(|e| buffer_id_to_u64(e.current_buffer())))?)?;
    buf.set("name", lua.create_function(|_, id: Option<u64>| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        e.meta(id).map(|m| m.name.clone())
    }))?)?;
    buf.set("kind", lua.create_function(|_, id: Option<u64>| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        e.meta(id).map(|m| m.major.clone())
    }))?)?;
    buf.set("modes", lua.create_function(|_, id: Option<u64>| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        e.meta(id).map(|m| m.minor_modes.clone()).unwrap_or_default()
    }))?)?;
    buf.set("list", lua.create_function(|lua, ()| {
        let list = ed(|e| e.buffers.iter().filter(|(_, s)| s.meta.major != crate::buffers::empty::KIND).map(|(id, s)| json!({"id": buffer_id_to_u64(id), "name": s.meta.name, "kind": s.meta.major})).collect::<Vec<_>>())?;
        lua_of(lua, &list)
    })?)?;
    buf.set("create", lua.create_function(|lua, (kind, name, params): (String, Option<String>, Option<LuaValue>)| {
        let p: Value = params.map(|v| json_of(lua, v).unwrap_or(Value::Null)).unwrap_or(Value::Null);
        ed(|e| e.create_buffer(&kind, name.as_deref(), &p).map(buffer_id_to_u64).map_err(|err| mlua::Error::runtime(format!("{err:#}"))))?
    })?)?;
    buf.set("show", lua.create_function(|_, id: u64| ed(|e| e.show_buffer(buffer_id_from_u64(id))))?)?;
    // serpis.buffer.kill(id?, {confirm = true}): with `confirm`, ask like kill-buffer does.
    buf.set("kill", lua.create_function(|_, (id, opts): (Option<u64>, Option<Table>)| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        if opts.and_then(|o| o.get::<bool>("confirm").ok()).unwrap_or(false) {
            e.kill_buffer_interactive(id)
        } else {
            e.kill_buffer(id)
        }
    }))?)?;
    buf.set("hidden", lua.create_function(|_, ()| ed(|e| e.hidden_buffers().into_iter().map(buffer_id_to_u64).collect::<Vec<_>>()))?)?;
    buf.set("process", lua.create_function(|lua, id: Option<u64>| {
        let v = ed(|e| {
            let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
            match e.process_status(id) {
                crate::ProcessStatus::None => Value::Null,
                crate::ProcessStatus::Idle => json!({"running": false}),
                crate::ProcessStatus::Running(p) => json!({"running": true, "name": p}),
            }
        })?;
        lua_of(lua, &v)
    })?)?;
    // serpis.buffer.activity(id?): {state, detail, program, attention, seconds}.
    buf.set("activity", lua.create_function(|lua, id: Option<u64>| {
        let v = ed(|e| {
            let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
            let a = e.buffer_activity(id);
            let t = e.sidebar.tracked.get(&id);
            json!({
                "state": a.state.as_str(), "detail": a.detail, "program": a.program,
                "attention": t.is_some_and(|t| t.attention),
                "seconds": t.map(|t| t.since.elapsed().as_secs()).unwrap_or(0),
            })
        })?;
        lua_of(lua, &v)
    })?)?;
    // serpis.buffer.set_activity(id?, {state = "waiting", detail = "needs approval"} | nil): override what a buffer reports.
    buf.set("set_activity", lua.create_function(|lua, (id, spec): (Option<u64>, LuaValue)| {
        let v: Value = if spec.is_nil() { Value::Null } else { json_of(lua, spec)? };
        ed(|e| {
            let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
            if let Some(m) = e.meta_mut(id) {
                if v.is_null() {
                    m.vars.remove("activity");
                } else {
                    m.vars.insert("activity".into(), v);
                }
            }
        })
    })?)?;
    buf.set("title", lua.create_function(|_, id: Option<u64>| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        e.buffer_title(id)
    }))?)?;
    buf.set("set_title", lua.create_function(|_, (id, title): (Option<u64>, Option<String>)| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        e.set_buffer_title(id, title);
    }))?)?;
    buf.set("by_name", lua.create_function(|_, name: String| ed(|e| e.buffer_by_name(&name).map(buffer_id_to_u64)))?)?;
    buf.set("exists", lua.create_function(|_, id: u64| ed(|e| e.buffers.contains_key(buffer_id_from_u64(id))))?)?;
    buf.set("directory", lua.create_function(|_, id: Option<u64>| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        e.buffer_directory(id).map(|d| d.to_string_lossy().into_owned())
    }))?)?;
    buf.set("machine", lua.create_function(|_, id: Option<u64>| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        e.buffer_machine(id)
    }))?)?;
    // Highlight a range for a moment: start/end are {line, col} (1-based, end exclusive).
    buf.set("highlight", lua.create_function(|_, (start, end, opts): (Vec<usize>, Vec<usize>, Option<Table>)| {
        let duration = opts.as_ref().and_then(|o| o.get::<u64>("duration").ok()).unwrap_or(150);
        let color = opts.as_ref().and_then(|o| o.get::<String>("color").ok()).and_then(|c| parse_hex(&c));
        let buffer: Option<u64> = opts.as_ref().and_then(|o| o.get::<u64>("buffer").ok());
        let pos = |v: &[usize]| crate::text::Pos::new(v.first().copied().unwrap_or(1).saturating_sub(1), v.get(1).copied().unwrap_or(1).saturating_sub(1));
        ed(|e| {
            let id = buffer.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
            e.flash_region(id, pos(&start), pos(&end), Duration::from_millis(duration), color);
        })
    })?)?;
    buf.set("text", lua.create_function(|_, ()| ed(|e| {
        let id = e.current_buffer();
        e.with_buffer(id, |b, _| b.full_text()).flatten()
    }))?)?;
    // serpis.buffer.visible(): the first and last line on screen (1-based) of the focused buffer.
    buf.set("visible", lua.create_function(|_, ()| ed(|e| {
        let r = e.with_surface(|s, _| s.visible_lines()).unwrap_or(0..0);
        (r.start + 1, r.end)
    }))?)?;
    buf.set("line", lua.create_function(|_, n: usize| ed(|e| e.with_surface(|s, _| s.line(n.saturating_sub(1)))))?)?;
    buf.set("insert", lua.create_function(|_, text: String| ed(|e| e.self_insert(&text)))?)?;
    buf.set("cursor", lua.create_function(|_, ()| ed(|e| {
        let c = e.with_surface(|s, _| s.cursor());
        (c.map(|c| c.line + 1), c.map(|c| c.col + 1))
    }))?)?;
    buf.set("region", lua.create_function(|_, ()| ed(|e| {
        let sel = crate::packages::vim::selection(e)?;
        e.with_surface(|s, _| s.text_range(sel.0, sel.1))
    }))?)?;
    buf.set("set_cursor", lua.create_function(|_, (line, col): (usize, usize)| ed(|e| {
        e.with_surface(|s, _| s.set_cursor(crate::text::Pos::new(line.saturating_sub(1), col.saturating_sub(1))));
    }))?)?;
    buf.set("set_local", lua.create_function(|lua, (key, v): (String, LuaValue)| {
        let v: Value = json_of(lua, v)?;
        ed(|e| {
            let id = e.current_buffer();
            if let Some(m) = e.meta_mut(id) {
                m.vars.insert(key, v);
            }
        })
    })?)?;
    buf.set("add_mode", lua.create_function(|_, (mode, id): (String, Option<u64>)| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        if let Some(m) = e.meta_mut(id) {
            if !m.has_mode(&mode) {
                m.minor_modes.insert(0, mode);
            }
        }
    }))?)?;
    buf.set("remove_mode", lua.create_function(|_, (mode, id): (String, Option<u64>)| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        if let Some(m) = e.meta_mut(id) {
            m.minor_modes.retain(|x| *x != mode);
        }
    }))?)?;
    s.set("buffer", buf)?;

    // Windows.
    let win = lua.create_table()?;
    win.set("split", lua.create_function(|_, dir: Option<String>| ed(|e| {
        e.split_window(dir.as_deref() == Some("below"));
    }))?)?;
    win.set("delete", lua.create_function(|_, ()| ed(|e| {
        let r = e.target_node();
        e.delete_node(r)
    }))?)?;
    // Close the view (the last window buries its buffer instead); buffers are never killed.
    win.set("close", lua.create_function(|_, ()| ed(|e| e.close_window()))?)?;
    win.set("only", lua.create_function(|_, ()| ed(|e| e.delete_other_windows()))?)?;
    win.set("other", lua.create_function(|_, n: Option<isize>| ed(|e| e.other_window(n.unwrap_or(1))))?)?;
    // Directional focus, and i3-style move of the focused window (or selected container).
    win.set("focus", lua.create_function(|_, dir: String| ed(|e| e.windmove(&dir)))?)?;
    win.set("move", lua.create_function(|_, dir: String| {
        let d = crate::layout::Dir::parse(&dir).ok_or_else(|| mlua::Error::runtime(format!("bad direction {dir}")))?;
        ed(|e| e.move_window(d))
    })?)?;
    win.set("focus_parent", lua.create_function(|_, ()| ed(|e| e.focus_parent()))?)?;
    win.set("focus_child", lua.create_function(|_, ()| ed(|e| e.focus_child()))?)?;
    // serpis.window.layout() returns the focused container's layout; layout("tabbed") sets it.
    win.set("layout", lua.create_function(|_, kind: Option<String>| ed(|e| {
        if let Some(k) = kind.as_deref() {
            let k = crate::layout::Kind::parse(k).ok_or_else(|| mlua::Error::runtime(format!("bad layout {k}")))?;
            e.set_layout_kind(k);
        }
        Ok(e.layout_kind().map(|k| k.name().to_string()))
    })?)?)?;
    win.set("fullscreen", lua.create_function(|_, on: Option<bool>| ed(|e| {
        let on = on.unwrap_or(e.layout.fullscreen.is_none());
        e.layout.fullscreen = on.then_some(e.focused);
        on
    }))?)?;
    win.set("resize", lua.create_function(|_, (dir, amount): (String, Option<f32>)| ed(|e| {
        let r = e.target_node();
        let a = amount.unwrap_or(0.05);
        match dir.as_str() {
            "wider" => e.layout.resize(r, true, a),
            "narrower" => e.layout.resize(r, true, -a),
            "taller" => e.layout.resize(r, false, a),
            "shorter" => e.layout.resize(r, false, -a),
            _ => false,
        }
    }))?)?;
    win.set("count", lua.create_function(|_, ()| ed(|e| e.layout.leaves().len()))?)?;
    // Windows of the current workspace: {id, buffer, focused, visible, rect = {x, y, w, h}}.
    win.set("list", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            let visible = e.layout.visible_leaves();
            e.layout
                .leaves()
                .into_iter()
                .map(|w| {
                    let r = e.windows[w].rect;
                    json!({
                        "id": crate::editor::window_id_to_u64(w),
                        "buffer": buffer_id_to_u64(e.windows[w].buffer),
                        "focused": w == e.focused,
                        "visible": visible.contains(&w),
                        "rect": if r.is_positive() { json!({"x": r.min.x, "y": r.min.y, "w": r.width(), "h": r.height()}) } else { Value::Null },
                    })
                })
                .collect::<Vec<_>>()
        })?;
        lua_of(lua, &v)
    })?)?;
    // serpis.window.place(win, target, zone): what a mouse drop does. zone is "left", "right",
    // "up", "down" (split there) or "center" (tab them together).
    win.set("place", lua.create_function(|_, (w, target, zone): (u64, u64, String)| {
        let z = crate::layout::Zone::parse(&zone).ok_or_else(|| mlua::Error::runtime(format!("bad zone {zone}")))?;
        ed(|e| {
            let (w, t) = (crate::editor::window_id_from_u64(w), crate::editor::window_id_from_u64(target));
            e.drop_node(crate::layout::NodeRef::Window(w), crate::layout::NodeRef::Window(t), z)
        })
    })?)?;
    // serpis.window.place_tab(win, tab_of, index): into the tab group holding window `tab_of`.
    win.set("place_tab", lua.create_function(|_, (w, of, index): (u64, u64, usize)| {
        ed(|e| {
            let w = crate::layout::NodeRef::Window(crate::editor::window_id_from_u64(w));
            match e.layout.parent_of(crate::layout::NodeRef::Window(crate::editor::window_id_from_u64(of))) {
                Some(cid) => e.drop_into(w, cid, index.saturating_sub(1)),
                None => false,
            }
        })
    })?)?;
    win.set("focus_id", lua.create_function(|_, w: u64| ed(|e| e.focus_window(crate::editor::window_id_from_u64(w))))?)?;
    win.set("configuration", lua.create_function(|lua, ()| {
        let c = ed(|e| e.window_configuration())?;
        lua_of(lua, &c)
    })?)?;
    win.set("set_configuration", lua.create_function(|lua, conf: LuaValue| {
        let conf: Value = json_of(lua, conf)?;
        ed(|e| e.set_window_configuration(&conf).map_err(|err| mlua::Error::runtime(format!("{err:#}"))))?
    })?)?;
    win.set("buffers", lua.create_function(|_, ()| ed(|e| e.visible_buffers().into_iter().map(buffer_id_to_u64).collect::<Vec<_>>()))?)?;
    s.set("window", win)?;

    // Workspaces.
    let wsp = lua.create_table()?;
    wsp.set("current", lua.create_function(|_, ()| ed(|e| e.workspace.clone()))?)?;
    wsp.set("previous", lua.create_function(|_, ()| ed(|e| e.prev_workspace.clone()))?)?;
    wsp.set("list", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            e.workspace_names()
                .into_iter()
                .map(|n| json!({
                    "name": n,
                    "display": e.workspace_display(&n),
                    "current": n == e.workspace,
                    "empty": e.workspace_is_empty(&n),
                    "buffers": e.workspace_buffers(&n).into_iter().map(buffer_id_to_u64).collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>()
        })?;
        lua_of(lua, &v)
    })?)?;
    wsp.set("switch", lua.create_function(|_, name: LuaValue| {
        let name = match name {
            LuaValue::Integer(i) => i.to_string(),
            LuaValue::Number(n) => (n as i64).to_string(),
            LuaValue::String(s) => s.to_string_lossy().to_string(),
            _ => return Err(mlua::Error::runtime("workspace name expected")),
        };
        ed(|e| e.switch_workspace(&name))
    })?)?;
    // serpis.workspace.move_window(name, {follow = bool}): the focused window or selected container.
    wsp.set("move_window", lua.create_function(|_, (name, opts): (LuaValue, Option<Table>)| {
        let name = match name {
            LuaValue::Integer(i) => i.to_string(),
            LuaValue::Number(n) => (n as i64).to_string(),
            LuaValue::String(s) => s.to_string_lossy().to_string(),
            _ => return Err(mlua::Error::runtime("workspace name expected")),
        };
        ed(|e| {
            let follow = opts.and_then(|o| o.get::<bool>("follow").ok()).unwrap_or_else(|| e.var_bool("workspace-move-follows"));
            let r = e.target_node();
            e.move_to_workspace(r, &name, follow)
        })
    })?)?;
    wsp.set("rename", lua.create_function(|_, (from, to): (String, String)| {
        ed(|e| e.rename_workspace(&from, &to).map_err(|err| mlua::Error::runtime(format!("{err:#}"))))?
    })?)?;
    wsp.set("back_and_forth", lua.create_function(|_, ()| ed(|e| {
        if let Some(p) = e.prev_workspace.clone() {
            e.switch_workspace(&p);
        }
    }))?)?;
    s.set("workspace", wsp)?;

    // Projects.
    let project = lua.create_table()?;
    project.set("root", lua.create_function(|_, dir: String| Ok(crate::project::root(std::path::Path::new(&dir)).map(|p| p.to_string_lossy().into_owned())))?)?;
    project.set("name", lua.create_function(|_, dir: String| Ok(crate::project::name(std::path::Path::new(&dir))))?)?;
    project.set("of_buffer", lua.create_function(|_, id: Option<u64>| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        e.local_directory(id).and_then(|d| crate::project::name(&d))
    }))?)?;
    // serpis.project.repo(dir): {worktree, main, branch, linked} for the repository around dir.
    project.set("repo", lua.create_function(|lua, dir: String| {
        match crate::git::repo(std::path::Path::new(&crate::expand_home(&dir))) {
            Some(r) => lua_of(lua, &json!({"worktree": r.worktree.to_string_lossy(), "main": r.main.to_string_lossy(), "branch": r.head_label(), "linked": r.is_linked()})),
            None => Ok(LuaValue::Nil),
        }
    })?)?;
    // serpis.project.worktrees(dir): {path, branch, head, main, locked} (runs git).
    project.set("worktrees", lua.create_function(|lua, dir: String| {
        let list = crate::git::worktrees(&crate::expand_home(&dir)).map_err(|e| mlua::Error::runtime(format!("{e:#}")))?;
        let v: Vec<Value> = list.iter().map(|w| json!({"path": w.path.to_string_lossy(), "branch": w.branch, "head": w.head, "main": w.main, "locked": w.locked})).collect();
        lua_of(lua, &v)
    })?)?;
    // serpis.project.new_worktree(dir, branch, {kind = "chat"|"terminal"|false, on_done = fn(path)}).
    project.set("new_worktree", lua.create_function(|lua, (dir, branch, opts): (String, String, Option<Table>)| {
        let kind: Option<String> = match opts.as_ref().map(|o| o.get::<LuaValue>("kind")).transpose()? {
            Some(LuaValue::Boolean(false)) => None,
            Some(LuaValue::String(k)) => Some(k.to_string_lossy().to_string()),
            _ => Some("chat".into()),
        };
        let on_done: Option<Function> = opts.as_ref().and_then(|o| o.get("on_done").ok());
        let base: Option<String> = opts.as_ref().and_then(|o| o.get("base").ok());
        let l = lua.clone();
        let done = on_done.map(|f| SendPtr(Box::new((l, f))));
        ed(|e| crate::sidebar::create_worktree(e, crate::expand_home(&dir), branch, base, move |e, path| {
            if let Some(k) = kind {
                if let Err(err) = e.new_buffer_in(&k, &path) {
                    e.error(format!("{err:#}"));
                }
            }
            if let Some(SendPtr(b)) = done {
                let (lua, f) = *b;
                call(e, &lua, &f, &json!(path.to_string_lossy()));
            }
        }))
    })?)?;
    project.set("add", lua.create_function(|_, dir: String| ed(|e| crate::sidebar::add_project(e, &crate::expand_home(&dir))))?)?;
    project.set("remove", lua.create_function(|_, dir: String| ed(|e| crate::sidebar::remove_project(e, &crate::expand_home(&dir))))?)?;
    // serpis.project.list(): the sidebar's groups: {root, name, git, worktrees = {{path, branch, main, status, buffers}}}.
    project.set("list", lua.create_function(|lua, ()| {
        let v = ed(|e| crate::sidebar::projects(e).iter().map(crate::sidebar::Project::to_json).collect::<Vec<_>>())?;
        lua_of(lua, &v)
    })?)?;
    s.set("project", project)?;

    // The sidebar.
    let sb = lua.create_table()?;
    sb.set("toggle", lua.create_function(|_, on: Option<bool>| ed(|e| {
        let on = on.unwrap_or(!e.var_bool("sidebar-visible"));
        crate::sidebar::set_visible(e, on);
        on
    }))?)?;
    sb.set("visible", lua.create_function(|_, ()| ed(|e| e.var_bool("sidebar-visible")))?)?;
    sb.set("focus", lua.create_function(|_, on: Option<bool>| ed(|e| {
        if on.unwrap_or(true) {
            crate::sidebar::focus(e);
        } else {
            e.sidebar.focused = false;
        }
    }))?)?;
    sb.set("focused", lua.create_function(|_, ()| ed(|e| e.sidebar.focused))?)?;
    sb.set("query", lua.create_function(|_, q: Option<String>| ed(|e| {
        if let Some(q) = q {
            e.sidebar.query = q;
            e.sidebar.selected = 0;
        }
        e.sidebar.query.clone()
    }))?)?;
    // serpis.sidebar.items(query?): every buffer as {buffer, name, title, kind, project, worktree,
    // branch, state, detail, program, seconds, agent, attention, visible, current}; with a query, the matches.
    sb.set("items", lua.create_function(|lua, q: Option<String>| {
        let v = ed(|e| {
            let list = match q.filter(|q| !q.is_empty()) {
                Some(q) => crate::sidebar::search(e, &q),
                None => crate::sidebar::items(e),
            };
            list.iter().map(crate::sidebar::Item::to_json).collect::<Vec<_>>()
        })?;
        lua_of(lua, &v)
    })?)?;
    // serpis.sidebar.selected(): the selected row as {kind = "pin"|"buffer"|"project"|"worktree", id|path}.
    sb.set("selected", lua.create_function(|lua, ()| {
        let v = ed(|e| match e.sidebar.rows.get(e.sidebar.selected) {
            Some(crate::sidebar::RowRef::Pinned(pin)) => json!({"kind": "pin", "machine": pin.machine, "id": pin.id}),
            Some(crate::sidebar::RowRef::Item(id)) => json!({"kind": "buffer", "id": buffer_id_to_u64(*id)}),
            Some(crate::sidebar::RowRef::Project(p)) => json!({"kind": "project", "path": p.to_string_lossy()}),
            Some(crate::sidebar::RowRef::Worktree(p)) => json!({"kind": "worktree", "path": p.to_string_lossy()}),
            Some(crate::sidebar::RowRef::Session(p)) => json!({"kind": "session", "path": p.to_string_lossy()}),
            None => Value::Null,
        })?;
        lua_of(lua, &v)
    })?)?;
    sb.set("open", lua.create_function(|_, id: u64| ed(|e| e.open_buffer(buffer_id_from_u64(id))))?)?;
    s.set("sidebar", sb)?;

    // Jumps (avy/hop): serpis.jump.run{regex = "...", group = 1 | "first", action = "goto" | "copy"
    // | function(t) ... end, highlight = bool, all_windows = bool}. A function action gets
    // {buffer, line, col, end_col, text}.
    let jump = lua.create_table()?;
    jump.set("run", lua.create_function(|lua, spec: Table| {
        let pattern: String = spec.get("regex")?;
        let re = regex::Regex::new(&pattern).map_err(|e| mlua::Error::runtime(e.to_string()))?;
        let action = match spec.get::<LuaValue>("action")? {
            LuaValue::Function(f) => {
                let l = lua.clone();
                crate::jump::Action::Custom(std::rc::Rc::new(move |e: &mut Editor, t: &crate::jump::Target| {
                    let (part, start, end) = (t.part, t.start, t.end);
                    let text = e
                        .with_buffer(t.buffer, |b, _| {
                            let original = b.part();
                            b.set_part(part);
                            let text = b.surface().map(|s| s.text_range(start, end));
                            b.set_part(original);
                            text
                        })
                        .flatten()
                        .unwrap_or_default();
                    let arg = json!({"buffer": buffer_id_to_u64(t.buffer), "line": start.line + 1, "col": start.col + 1, "end_col": end.col + 1, "text": text});
                    call(e, &l, &f, &arg);
                }))
            }
            LuaValue::String(s) if s.to_string_lossy() == "copy" => crate::jump::Action::Copy,
            _ => crate::jump::Action::Goto,
        };
        let mut s = crate::jump::Spec::new(re, action);
        s.group = match spec.get::<LuaValue>("group")? {
            LuaValue::Integer(n) => crate::jump::Group::Nth(n.max(0) as usize),
            LuaValue::Number(n) => crate::jump::Group::Nth(n.max(0.0) as usize),
            LuaValue::String(g) if g.to_string_lossy() == "first" => crate::jump::Group::FirstMatched,
            _ => crate::jump::Group::Whole,
        };
        s.highlight = spec.get::<Option<bool>>("highlight")?.unwrap_or(false);
        s.all_windows = spec.get::<Option<bool>>("all_windows")?;
        s.inline_code = spec.get::<Option<bool>>("inline_code")?.unwrap_or(false);
        ed(|e| crate::jump::run(e, s))
    })?)?;
    // serpis.jump.labels(): the labels on screen, {label, buffer, line, col, text} (for tests).
    jump.set("labels", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            let Some(j) = &e.jump.active else { return Vec::new() };
            let (targets, labels, typed) = (j.targets.clone(), j.labels.clone(), j.typed.clone());
            targets
                .iter()
                .zip(labels)
                .filter(|(_, l)| l.starts_with(&typed))
                .map(|(t, l)| {
                    // The target's text, read from its buffer part.
                    let text = e
                        .with_buffer(t.buffer, |b, _| {
                            let original = b.part();
                            b.set_part(t.part);
                            let text = b.surface().map(|s| s.text_range(t.start, t.end));
                            b.set_part(original);
                            text
                        })
                        .flatten();
                    json!({"label": l, "buffer": buffer_id_to_u64(t.buffer), "line": t.start.line + 1, "col": t.start.col + 1, "part": t.part, "text": text})
                })
                .collect::<Vec<_>>()
        })?;
        lua_of(lua, &v)
    })?)?;
    jump.set("cancel", lua.create_function(|_, ()| ed(crate::jump::cancel))?)?;
    s.set("jump", jump)?;

    // Sessions.
    let sess = lua.create_table()?;
    // serpis.session.list(function(list) ... end): saved sessions, newest first, as
    // {path, id, cwd, project, name, title, first_prompt, last_prompt, messages, model, seconds}.
    sess.set("list", lua.create_function(|lua, f: Function| {
        let l = lua.clone();
        ed(|e| crate::session_ui::scan_then(e, false, move |e| {
            let v: Vec<Value> = e
                .sessions
                .list
                .iter()
                .map(|i| json!({
                    "path": i.path.to_string_lossy(), "id": i.id, "cwd": i.cwd.to_string_lossy(),
                    "project": i.project.as_ref().map(|p| p.to_string_lossy()), "name": i.name, "title": i.title(),
                    "first_prompt": i.first_prompt, "last_prompt": i.last_prompt, "messages": i.messages, "model": i.model,
                    "seconds": i.modified.and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()),
                }))
                .collect();
            call(e, &l, &f, &json!(v));
        }))
    })?)?;
    // serpis.session.resume(path, {show = false}?): load a session into a chat; returns its buffer id.
    sess.set("resume", lua.create_function(|_, (path, opts): (String, Option<Table>)| {
        let show = opts.and_then(|o| o.get::<bool>("show").ok()).unwrap_or(true);
        ed(|e| {
            let p = crate::expand_home(&path);
            let r = if show { crate::session_ui::resume(e, &p) } else { crate::session_ui::restore(e, &p, false) };
            r.map(buffer_id_to_u64).map_err(|err| mlua::Error::runtime(format!("{err:#}")))
        })?
    })?)?;
    // serpis.session.of(buffer?): the session file a chat records to.
    sess.set("of", lua.create_function(|_, id: Option<u64>| ed(|e| {
        let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
        crate::session_ui::session_of(e, id).map(|p| p.to_string_lossy().into_owned())
    }))?)?;
    sess.set("directory", lua.create_function(|_, ()| ed(|e| crate::session_ui::session_root(e).to_string_lossy().into_owned()))?)?;
    s.set("session", sess)?;

    // `serpis.highlight.on_yank(event, opts)`: flash the yanked region, like Neovim's
    // `vim.highlight.on_yank()` (call it from a `text-yanked` hook).
    let hl = lua.create_table()?;
    hl.set("on_yank", lua.create_function(|lua, (e, opts): (Table, Option<Table>)| {
        let serpis: Table = lua.globals().get("serpis")?;
        let buffer: Table = serpis.get("buffer")?;
        let highlight: Function = buffer.get("highlight")?;
        let o = match opts {
            Some(o) => o,
            None => lua.create_table()?,
        };
        if o.get::<LuaValue>("buffer")?.is_nil() {
            o.set("buffer", e.get::<LuaValue>("buffer")?)?;
        }
        highlight.call::<()>((e.get::<LuaValue>("start")?, e.get::<LuaValue>("end")?, o))
    })?)?;
    s.set("highlight", hl)?;

    // UI segments.
    let ui = lua.create_table()?;
    for (key, header) in [("status", false), ("header", true)] {
        ui.set(key, lua.create_function(move |lua, (name, f, opts): (String, Function, Option<Table>)| {
            let lua = lua.clone();
            let command: Option<String> = opts.and_then(|o| o.get("command").ok());
            ed(|e| {
                e.add_segment(header, &name, OWNER, move |e, buf| {
                    let arg = buf.map(|b| json!(buffer_id_to_u64(b))).unwrap_or(Value::Null);
                    call(e, &lua, &f, &arg).and_then(|v| v.as_str().map(str::to_string))
                });
                if header {
                    e.set_segment_command(&name, command);
                }
            })
        })?)?;
    }
    s.set("ui", ui)?;

    // Prompts with completion and optional live preview.
    let mb = lua.create_table()?;
    mb.set("read", lua.create_function(|lua, spec: Table| {
        let prompt: String = spec.get("prompt").unwrap_or_else(|_| "> ".into());
        let mut cands = Vec::new();
        if let Ok(list) = spec.get::<Table>("candidates") {
            for v in list.sequence_values::<LuaValue>() {
                match v? {
                    LuaValue::String(s) => cands.push(crate::minibuffer::Candidate::new(s.to_string_lossy().to_string())),
                    LuaValue::Table(t) => {
                        cands.push(candidate_of(&t)?);
                    }
                    _ => {}
                }
            }
        }
        let require_match: bool = spec.get("require_match").unwrap_or(false);
        let keep_order = !spec.get::<bool>("sort").unwrap_or(true);
        let initial: Option<String> = spec.get("initial").ok();
        let on_accept: Option<Function> = spec.get("on_accept").ok();
        let on_select: Option<Function> = spec.get("on_select").ok();
        let on_cancel: Option<Function> = spec.get("on_cancel").ok();
        let frecency: Option<String> = spec.get("frecency").ok();
        let on_toggle: Option<Function> = spec.get("on_toggle").ok();
        let searchable = spec.get::<Option<bool>>("search").ok().flatten().unwrap_or(true);
        let preview: Option<Function> = spec.get("preview").ok();
        let preview_layout = match spec.get::<Option<String>>("preview_layout").ok().flatten() {
            Some(l) => Some(crate::minibuffer::PreviewLayout::parse(&l).ok_or_else(|| mlua::Error::runtime(format!("preview_layout: {l:?} is not right, down, window or off")))?),
            None => None,
        };
        let l = lua.clone();
        ed(|e| {
            let la = l.clone();
            e.completing_read(&prompt, cands, require_match, move |e, c, input| {
                if let Some(f) = on_accept {
                    call(e, &la, &f, &json!({"value": c.map(|c| c.value), "input": input}));
                }
            });
            if let (Some(i), Some(m)) = (initial, e.minibuffer.as_mut()) {
                m.input.set_text(&i);
                m.input.move_to_end();
            }
            let ls = l.clone();
            let select = on_select.map(|f| -> crate::minibuffer::SelectFn {
                std::rc::Rc::new(move |e: &mut Editor, c: Option<&crate::minibuffer::Candidate>| {
                    call(e, &ls, &f, &json!(c.map(|c| c.value.clone())));
                })
            });
            let lc = l.clone();
            let cancel = on_cancel.map(|f| -> crate::minibuffer::CancelFn {
                Box::new(move |e: &mut Editor| {
                    call(e, &lc, &f, &Value::Null);
                })
            });
            e.minibuffer_preview(select, cancel, keep_order);
            let lt = l.clone();
            if let Some(m) = e.minibuffer.as_mut() {
                m.searchable = searchable;
                m.on_toggle = on_toggle.map(|f| -> crate::minibuffer::ToggleFn {
                    std::rc::Rc::new(move |e: &mut Editor, c: &crate::minibuffer::Candidate| {
                        call(e, &lt, &f, &json!(c.value));
                    })
                });
            }
            let lp = l.clone();
            if let Some(m) = e.minibuffer.as_mut() {
                m.preview.layout = preview_layout;
                m.previewer = preview.map(|f| -> crate::minibuffer::PreviewFn {
                    std::rc::Rc::new(move |e: &mut Editor, c: &crate::minibuffer::Candidate| preview_of(e, &lp, &f, &c.value))
                });
            }
            if let Some(cat) = &frecency {
                e.minibuffer_frecency(cat, !keep_order);
            }
        })
    })?)?;
    // serpis.minibuffer.y_or_n(prompt, function(yes) ... end): one-key yes/no question.
    mb.set("y_or_n", lua.create_function(|lua, (prompt, f): (String, Function)| {
        let l = lua.clone();
        ed(|e| e.y_or_n(&prompt, move |e, yes| {
            call(e, &l, &f, &json!(yes));
        }))
    })?)?;
    // serpis.minibuffer.loading(on?): show (true) or hide (false) the open prompt's loading bar,
    // or (no argument) whether it shows.
    mb.set("loading", lua.create_function(|_, on: Option<bool>| {
        ed(|e| match on {
            Some(on) => {
                e.minibuffer_loading(on);
                on
            }
            None => e.minibuffer.as_ref().is_some_and(|m| m.loading),
        })
    })?)?;
    // serpis.minibuffer.set_candidates(list): replace the open prompt's candidates (strings or
    // {label, value, detail}), e.g. once a list fetched in the background arrives.
    mb.set("set_candidates", lua.create_function(|_, list: Table| {
        let mut cands = Vec::new();
        for v in list.sequence_values::<LuaValue>() {
            match v? {
                LuaValue::String(s) => cands.push(crate::minibuffer::Candidate::new(s.to_string_lossy().to_string())),
                LuaValue::Table(t) => {
                    cands.push(candidate_of(&t)?);
                }
                _ => {}
            }
        }
        ed(|e| e.minibuffer_set_candidates(cands))
    })?)?;
    s.set("minibuffer", mb)?;

    // serpis.busy.start(key, label) / .stop(key) / .list(): work in progress, shown as a card
    // with a spinner (busy-indicator) until stopped; starting a key again changes its label.
    let busy = lua.create_table()?;
    busy.set("start", lua.create_function(|_, (key, label): (String, String)| ed(|e| e.busy_start(&key, &label)))?)?;
    busy.set("stop", lua.create_function(|_, key: String| ed(|e| e.busy_stop(&key)))?)?;
    busy.set("list", lua.create_function(|lua, ()| {
        let v = ed(|e| json!(e.busy.iter().map(|b| json!({"key": b.key, "label": b.label, "seconds": b.since.elapsed().as_secs_f64()})).collect::<Vec<_>>()))?;
        lua_of(lua, &v)
    })?)?;
    s.set("busy", busy)?;

    // Keys.
    let keys = lua.create_table()?;
    keys.set("scheme", lua.create_function(|_, name: Option<String>| ed(|e| {
        // Re-running a config that names the active scheme must not reset buffer states.
        if let Some(n) = name.filter(|n| e.var_str("keybinding-scheme").as_deref() != Some(n)) {
            crate::packages::set_scheme(e, &n);
        }
        e.var_str("keybinding-scheme")
    }))?)?;
    keys.set("feed", lua.create_function(|_, seq: String| ed(|e| {
        match crate::keys::parse_seq(&seq) {
            Ok(chords) => {
                for c in chords {
                    e.handle_chord(c);
                }
                Ok(())
            }
            Err(err) => Err(mlua::Error::runtime(err)),
        }
    })?)?)?;
    s.set("keys", keys)?;

    // Agent.
    let agent = lua.create_table()?;
    agent.set(
        "tool",
        lua.create_function(|lua, spec: Table| {
            let name: String = spec.get("name")?;
            let description: String = spec.get("description").unwrap_or_default();
            let params: LuaValue = spec.get("parameters")?;
            let parameters: Value = if params.is_nil() { json!({"type": "object", "properties": {}}) } else { json_of(lua, params)? };
            let execute: Function = spec.get("execute")?;
            let tools: Table = match lua.named_registry_value::<Table>("serpis_tools") {
                Ok(t) => t,
                Err(_) => {
                    let t = lua.create_table()?;
                    lua.set_named_registry_value("serpis_tools", &t)?;
                    t
                }
            };
            tools.set(name.as_str(), execute)?;
            ed(|e| {
                let main = e.main_sender();
                e.register_tool(OWNER, std::sync::Arc::new(LuaTool { name, description, parameters, main }));
            })
        })?,
    )?;
    agent.set(
        "prompt",
        lua.create_function(|_, text: String| {
            ed(|e| {
                let id = e.current_buffer();
                let is_chat = e.meta(id).is_some_and(|m| m.major == "chat");
                let id = if is_chat {
                    id
                } else {
                    match e.create_buffer("chat", Some("*chat*"), &Value::Null) {
                        Ok(id) => {
                            e.show_buffer(id);
                            id
                        }
                        Err(err) => return Err(mlua::Error::runtime(format!("{err:#}"))),
                    }
                };
                e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, e| c.submit(e, text, false));
                Ok(())
            })?
        })?,
    )?;
    agent.set("model", lua.create_function(|_, spec: String| ed(|e| e.set_var("agent-model", Value::String(spec))))?)?;
    // serpis.agent.reload_models(): re-read models.json and auth.json.
    agent.set("reload_models", lua.create_function(|_, ()| ed(|e| {
        e.registry.reload();
        crate::remote::models_changed(e);
    }))?)?;
    // serpis.agent.models(): every known model, {spec, provider, id, name, reasoning, configured}.
    agent.set("models", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            let configured = e.registry.configured_providers();
            e.registry
                .models()
                .iter()
                .map(|m| json!({"spec": format!("{}/{}", m.provider, m.id), "provider": m.provider, "id": m.id, "name": m.name, "reasoning": m.reasoning, "configured": configured.contains(&m.provider)}))
                .collect::<Vec<_>>()
        })?;
        lua_of(lua, &v)
    })?)?;
    // serpis.agent.find_model("provider/model-id"): that model (as in models()) or nil.
    agent.set("find_model", lua.create_function(|lua, spec: String| {
        let v = ed(|e| e.find_model(&spec).map(|m| json!({"spec": spec, "provider": m.provider, "id": m.id, "name": m.name, "reasoning": m.reasoning, "configured": e.provider_configured(&m.provider)})))?;
        lua_of(lua, &v.unwrap_or(Value::Null))
    })?)?;
    // serpis.agent.claude_code_usage(function(usage, err) ... end, {machine = "box", advice = false}?):
    // Claude Code's /usage on that machine (this one by default), as its CLI answers.
    agent.set("claude_code_usage", lua.create_function(|lua, (f, opts): (Function, Option<Table>)| {
        let machine: Option<String> = opts.as_ref().and_then(|o| o.get("machine").ok());
        let advice: Option<bool> = opts.as_ref().and_then(|o| o.get("advice").ok());
        let l = lua.clone();
        ed(|e| {
            let advice = advice.unwrap_or_else(|| e.var_bool("claude-code-usage-advice"));
            crate::claude_usage::fetch(e, machine, advice, move |e, r| {
                let _ = match r {
                    Ok(u) => call(e, &l, &f, &u),
                    Err(err) => call_with(e, &l, &f, &[Value::Null, json!(err)]),
                };
            })
        })
    })?)?;
    // serpis.agent.codex_status(function(status, err) ... end, {machine = "box"}?):
    // Codex account and usage status on that machine (this one by default).
    agent.set("codex_status", lua.create_function(|lua, (f, opts): (Function, Option<Table>)| {
        let machine: Option<String> = opts.as_ref().and_then(|o| o.get("machine").ok());
        let l = lua.clone();
        ed(|e| {
            crate::codex_status::fetch(e, machine, move |e, result| {
                let _ = match result {
                    Ok(status) => call(e, &l, &f, &status),
                    Err(error) => call_with(e, &l, &f, &[Value::Null, json!(error)]),
                };
            })
        })
    })?)?;
    // serpis.agent.antigravity_usage(function(usage, err) ... end, {machine = "box"}?):
    // Antigravity plan usage (/usage) on that machine (this one by default).
    agent.set("antigravity_usage", lua.create_function(|lua, (f, opts): (Function, Option<Table>)| {
        let machine: Option<String> = opts.as_ref().and_then(|o| o.get("machine").ok());
        let l = lua.clone();
        ed(|e| {
            crate::antigravity_usage::fetch(e, machine, move |e, result| {
                let _ = match result {
                    Ok(usage) => call(e, &l, &f, &usage),
                    Err(error) => call_with(e, &l, &f, &[Value::Null, json!(error)]),
                };
            })
        })
    })?)?;
    s.set("agent", agent)?;

    // Chats. Every function takes the chat's buffer id first (nil: the current buffer).
    let chat = lua.create_table()?;
    let chat_id = |id: Option<u64>| ed(|e| e.chat_id(id.map(buffer_id_from_u64)).map_err(|err| mlua::Error::runtime(err.to_string())))?;
    // serpis.chat.list(): every chat as serpis.chat.info returns it.
    chat.set("list", lua.create_function(|lua, ()| {
        let v = ed(|e| e.chats.iter().map(|(id, c)| c.to_json(*id)).collect::<Vec<_>>())?;
        lua_of(lua, &v)
    })?)?;
    // serpis.chat.info(buf?): {buffer, model, thinking, running, usage, title, cwd, session}.
    chat.set("info", lua.create_function(move |lua, id: Option<u64>| {
        let id = chat_id(id)?;
        let v = ed(|e| e.chats.get(&id).map(|c| c.to_json(id)).unwrap_or(Value::Null))?;
        lua_of(lua, &v)
    })?)?;
    // serpis.chat.cache(buf?): {hit_rate, state, left, misses = {{cause, text, tokens, cost}}}.
    chat.set("cache", lua.create_function(move |lua, id: Option<u64>| {
        let id = chat_id(id)?;
        let v = ed(|e| e.chats.get(&id).map(|c| c.cache.clone()).unwrap_or(Value::Null))?;
        lua_of(lua, &v)
    })?)?;
    // serpis.chat.usage(buf?): the session's {input, output, cache_read, cache_write, total_tokens, cost}.
    chat.set("usage", lua.create_function(move |lua, id: Option<u64>| {
        let id = chat_id(id)?;
        let v = ed(|e| e.chats.get(&id).map(|c| crate::chat_api::usage_json(&c.usage)).unwrap_or_else(|| crate::chat_api::usage_json(&Default::default())))?;
        lua_of(lua, &v)
    })?)?;
    chat.set("running", lua.create_function(move |_, id: Option<u64>| {
        let id = chat_id(id)?;
        ed(|e| e.chats.get(&id).is_some_and(|c| c.running))
    })?)?;
    // serpis.chat.pin(buf?): keep a persistent shortcut to the chat.
    chat.set("pin", lua.create_function(move |_, id: Option<u64>| {
        let id = chat_id(id)?;
        ed(|e| crate::pins::pin(e, id).map_err(|err| mlua::Error::runtime(err.to_string())))?
    })?)?;
    // serpis.chat.unpin(buf?): remove its persistent shortcut.
    chat.set("unpin", lua.create_function(move |_, id: Option<u64>| {
        let id = chat_id(id)?;
        ed(|e| crate::pins::unpin(e, id).map_err(|err| mlua::Error::runtime(err.to_string())))?
    })?)?;
    // serpis.chat.pinned(): ordered persistent shortcuts, including closed saved sessions.
    chat.set("pinned", lua.create_function(|lua, ()| {
        let v = ed(|e| crate::pins::list(e).into_iter().map(|chat| chat.to_json()).collect::<Vec<_>>())?;
        lua_of(lua, &v)
    })?)?;
    // serpis.chat.abort(buf?): stop the running agent (safe from the chat's own hooks).
    chat.set("abort", lua.create_function(move |_, id: Option<u64>| {
        let id = chat_id(id)?;
        ed(|e| e.abort_chat(id))
    })?)?;
    // serpis.chat.set_model(buf?, "provider/model-id"): errors when unknown or without credentials.
    chat.set("set_model", lua.create_function(move |_, (id, spec): (Option<u64>, String)| {
        let id = chat_id(id)?;
        ed(|e| e.set_chat_model(id, &spec).map_err(|err| mlua::Error::runtime(err.to_string())))?
    })?)?;
    // serpis.chat.set_thinking(buf?, level): off, minimal, low, medium, high, xhigh, max (clamped to the model).
    chat.set("set_thinking", lua.create_function(move |_, (id, level): (Option<u64>, String)| {
        let id = chat_id(id)?;
        ed(|e| e.set_chat_thinking(id, &level).map_err(|err| mlua::Error::runtime(err.to_string())))?
    })?)?;
    // serpis.chat.prompt(buf?, text): send text as if typed (a running agent is steered).
    chat.set("prompt", lua.create_function(move |_, (id, text): (Option<u64>, String)| {
        let id = chat_id(id)?;
        ed(|e| e.with_chat_soon(id, move |c, e| {
            c.submit(e, text, false);
        }))
    })?)?;
    // serpis.chat.attach(buf?, path): attach an image file to the chat's next message.
    chat.set("attach", lua.create_function(move |_, (id, path): (Option<u64>, String)| {
        let id = chat_id(id)?;
        let path = crate::expand_home(&path);
        ed(|e| e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| c.attach_file(&path)))?
            .ok_or_else(|| mlua::Error::runtime("the chat is busy"))?
            .map_err(|err| mlua::Error::runtime(format!("{err:#}")))
    })?)?;
    // serpis.chat.attachments(buf?): images waiting for the next message: {name, width, height, mime}.
    chat.set("attachments", lua.create_function(move |lua, id: Option<u64>| {
        let id = chat_id(id)?;
        let v = ed(|e| {
            e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| {
                c.attachments.iter().map(|a| json!({"name": a.name, "width": a.image.w, "height": a.image.h, "mime": a.encoded.mime})).collect::<Vec<_>>()
            })
        })?;
        lua_of(lua, &v.unwrap_or_default())
    })?)?;
    chat.set("zoomed_image", lua.create_function(move |lua, id: Option<u64>| {
        let id = chat_id(id)?;
        let zoomed = ed(|e| e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| c.zoomed_image()))?.ok_or_else(|| mlua::Error::runtime("the chat is busy"))?;
        let v = zoomed.and_then(crate::images::size).map(|(w, h)| json!({"w": w, "h": h})).unwrap_or(Value::Null);
        lua_of(lua, &v)
    })?)?;
    chat.set("can_retry", lua.create_function(move |_, id: Option<u64>| {
        let id = chat_id(id)?;
        ed(|e| e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| c.can_retry()))?
            .ok_or_else(|| mlua::Error::runtime("the chat is busy"))
    })?)?;
    chat.set("retry", lua.create_function(move |_, id: Option<u64>| {
        let id = chat_id(id)?;
        ed(|e| e.with_chat_soon(id, |c, e| c.retry(e)))
    })?)?;
    // serpis.chat.transcript(buf?): the transcript's text as shown.
    chat.set("transcript", lua.create_function(move |_, id: Option<u64>| {
        let id = chat_id(id)?;
        ed(|e| e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, ed| c.transcript_text(ed)))?
            .ok_or_else(|| mlua::Error::runtime("the chat is busy"))
    })?)?;
    // serpis.chat.review(buf?): the chat's review of what the agent wrote: {comments = {{id,
    // entry, quote, label, text, kind, state}}, drafts, writing = {quote, label, kind, text, id}?}.
    chat.set("review", lua.create_function(move |lua, id: Option<u64>| {
        let id = chat_id(id)?;
        let v = ed(|e| e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| c.review_json()))?.ok_or_else(|| mlua::Error::runtime("the chat is busy"))?;
        lua_of(lua, &v)
    })?)?;
    // serpis.chat.challenges(buf?): the challenges of the chat's reports
    // (chat-report-challenge), oldest first.
    chat.set("challenges", lua.create_function(move |lua, id: Option<u64>| {
        let id = chat_id(id)?;
        let chat = ed(|e| e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| c.chat_id()))?.ok_or_else(|| mlua::Error::runtime("the chat is busy"))?;
        let v = ed(|e| {
            let runs = crate::chat_challenge::runs_of(e, &chat);
            Value::Array(runs.iter().map(|r| crate::chat_challenge::to_json(e, r)).collect())
        })?;
        lua_of(lua, &v)
    })?)?;
    // serpis.chat.whiteboard(buf?): the chat's Whiteboard Defense state (chat-whiteboard):
    // {poc, active, completed, nudge, form}.
    chat.set("whiteboard", lua.create_function(move |lua, id: Option<u64>| {
        let id = chat_id(id)?;
        let v = ed(|e| e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, ed| c.whiteboard_json(ed)))?.ok_or_else(|| mlua::Error::runtime("the chat is busy"))?;
        lua_of(lua, &v)
    })?)?;
    // serpis.chat.answering(buf?): the agent's questions being answered in the composer, or nil:
    // {question = n (shown, from 1), count, picks = {option numbers}, text = typed answer, questions}.
    chat.set("answering", lua.create_function(move |lua, id: Option<u64>| {
        let id = chat_id(id)?;
        let v = ed(|e| e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| c.answering_json()))?.ok_or_else(|| mlua::Error::runtime("the chat is busy"))?;
        lua_of(lua, &v)
    })?)?;
    // serpis.chat.append(buf?, type, data): add a custom entry to the chat's session (pi's
    // `custom` entries); it is restored when the session is resumed.
    chat.set("append", lua.create_function(move |lua, (id, kind, data): (Option<u64>, String, LuaValue)| {
        let id = chat_id(id)?;
        let data: Value = json_of(lua, data)?;
        ed(|e| e.append_chat_entry(id, &kind, data))
    })?)?;
    // serpis.chat.entries(buf?, type?): the chat's custom session entries' data, oldest first.
    chat.set("entries", lua.create_function(move |lua, (id, kind): (Option<u64>, Option<String>)| {
        let id = chat_id(id)?;
        let v = ed(|e| {
            e.chats
                .get(&id)
                .map(|c| c.entries.iter().filter(|(k, _)| kind.as_ref().is_none_or(|w| w == k)).map(|(_, d)| d.clone()).collect::<Vec<_>>())
                .unwrap_or_default()
        })?;
        lua_of(lua, &v)
    })?)?;
    s.set("chat", chat)?;

    // Fonts: serpis.font.set({ mono = "Intel One Mono", sans = ..., size = 15, mono_size = 14 }).
    let font = lua.create_table()?;
    font.set("set", lua.create_function(|_, t: Table| {
        ed(|e| {
            for (key, var) in [("mono", "font-mono"), ("sans", "font-sans")] {
                if let Ok(v) = t.get::<String>(key) {
                    e.set_var(var, Value::String(v));
                }
            }
            for (key, var) in [("size", "font-size"), ("mono_size", "font-mono-size")] {
                if let Ok(v) = t.get::<f64>(key) {
                    e.set_var(var, json!(v));
                }
            }
        })
    })?)?;
    font.set("get", lua.create_function(|lua, ()| {
        let v = ed(|e| json!({
            "mono": e.var("font-mono"),
            "sans": e.var("font-sans"),
            "size": e.theme.font_size,
            "mono_size": e.theme.mono_size,
        }))?;
        lua_of(lua, &v)
    })?)?;
    font.set("list", lua.create_function(|_, ()| Ok(crate::fonts::families()))?)?;
    s.set("font", font)?;

    // Theme.
    let theme = lua.create_table()?;
    theme.set("toggle", lua.create_function(|_, ()| ed(|e| e.call("toggle-theme")))?)?;
    theme.set("load", lua.create_function(|_, name: String| {
        ed(|e| e.load_theme(&name).map_err(|err| mlua::Error::runtime(format!("{err:#}"))))?
    })?)?;
    theme.set("list", lua.create_function(|_, ()| ed(|e| e.theme_names()))?)?;
    theme.set("current", lua.create_function(|_, ()| ed(|e| e.theme.name.clone()))?)?;
    // serpis.theme.colors(): the current colors as "#rrggbb": {accent, bg, fg, blue, ...}.
    theme.set("colors", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            let t = &e.theme;
            let h = crate::themes::hex;
            json!({
                "accent": h(t.accent), "bg": h(t.bg_alt), "fg": h(t.fg), "fg_dim": h(t.fg_dim), "border": h(t.border),
                "selection": h(t.selection), "blue": h(t.blue), "purple": h(t.purple), "cyan": h(t.cyan),
                "green": h(t.green), "yellow": h(t.yellow), "orange": h(t.accent2), "red": h(t.red),
            })
        })?;
        lua_of(lua, &v)
    })?)?;
    // Define a palette: {light=bool, bg=, fg=, bg_dim=, bg_inactive=, fg_dim=, border=, blue=,
    // selection=, cursor=, red=, green=, yellow=, purple=, cyan=, diff_add=, diff_del=, ansi={16 colors}}.
    theme.set("define", lua.create_function(|lua, (name, spec): (String, LuaValue)| {
        let spec: crate::themes::ThemeSpec = lua.from_value(spec)?;
        ed(|e| e.define_theme(&name, spec))
    })?)?;
    theme.set(
        "set",
        lua.create_function(|_, t: Table| {
            ed(|e| {
                if let Ok(v) = t.get::<f32>("font_size") {
                    e.theme.font_size = v;
                }
                if let Ok(v) = t.get::<f32>("mono_size") {
                    e.theme.mono_size = v;
                }
                if let Ok(v) = t.get::<String>("accent") {
                    if let Some(c) = parse_hex(&v) {
                        e.theme.accent = c;
                    }
                }
                if let Ok(v) = t.get::<String>("bg") {
                    if let Some(c) = parse_hex(&v) {
                        e.theme.bg = c;
                    }
                }
                if let Ok(v) = t.get::<String>("cursor") {
                    if let Some(c) = parse_hex(&v) {
                        e.theme.cursor = c;
                    }
                }
                e.theme.apply(&e.ctx);
            })
        })?,
    )?;
    s.set("theme", theme)?;

    // The wall clock, in seconds (fractions to the microsecond), for timing things.
    s.set("time", lua.create_function(|_, ()| Ok(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)))?)?;

    // Timers.
    s.set(
        "defer",
        lua.create_function(|lua, (ms, f): (u64, Function)| {
            let id = DEFERRED.with(|d| {
                let mut d = d.borrow_mut();
                d.1 += 1;
                let id = d.1;
                d.0.insert(id, (lua.clone(), f));
                id
            });
            ed(|e| {
                let main = e.main_sender();
                e.rt.spawn(async move {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    main.send(move |e| {
                        if let Some((lua, f)) = DEFERRED.with(|d| d.borrow_mut().0.remove(&id)) {
                            call(e, &lua, &f, &Value::Null);
                        }
                    });
                });
            })
        })?,
    )?;

    // Debug helpers (used by automated UI tests).
    let debug = lua.create_table()?;
    debug.set(
        "screenshot",
        // `quiet`: no message when saved (frames for a recording).
        lua.create_function(|_, (path, quiet): (String, Option<bool>)| {
            ed(|e| {
                let main = e.main_sender();
                let quiet = quiet.unwrap_or(false);
                e.ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                    let [w, h] = img.resolution();
                    let bytes: Vec<u8> = img.pixels().iter().flat_map(|c| c.to_array()).collect();
                    let r = image::RgbaImage::from_raw(w as u32, h as u32, bytes).map(|i| i.save(&path));
                    main.send(move |e| match r {
                        Some(Ok(())) if quiet => {}
                        Some(Ok(())) => e.message(format!("Screenshot saved to {path}")),
                        _ => e.error(format!("Screenshot failed: {path}")),
                    });
                })));
                e.ctx.request_repaint();
            })
        })?,
    )?;
    // Rows of controls that overlapped or spilled out this run (Editor::check_row).
    debug.set("layout_issues", lua.create_function(|lua, ()| lua_of(lua, &ed(|e| e.layout_issues.clone())?))?)?;
    // Resize the window (points), as for a recording.
    debug.set(
        "resize",
        lua.create_function(|_, (w, h): (f32, f32)| {
            ed(|e| e.ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(w, h))))
        })?,
    )?;
    // Inject raw platform input: key name as egui names it ("A", "Enter", "Backslash"),
    // modifiers as a list ("cmd", "super", "ctrl", "alt", "shift").
    debug.set(
        "key",
        lua.create_function(|_, (name, mods): (String, Option<Vec<String>>)| {
            let key = egui::Key::from_name(&name).ok_or_else(|| mlua::Error::runtime(format!("unknown key {name}")))?;
            let mut m = egui::Modifiers::NONE;
            let mut sup = false;
            for x in mods.unwrap_or_default() {
                match x.as_str() {
                    "cmd" | "super" => {
                        m.mac_cmd = cfg!(target_os = "macos");
                        m.command = cfg!(target_os = "macos");
                        sup = !cfg!(target_os = "macos");
                    }
                    "ctrl" => m.ctrl = true,
                    "alt" => m.alt = true,
                    "shift" => m.shift = true,
                    _ => {}
                }
            }
            ed(|e| {
                if sup {
                    e.injected_events.push(egui::Event::Key {
                        key: egui::Key::SuperLeft,
                        physical_key: Some(egui::Key::SuperLeft),
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                e.injected_events.push(egui::Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers: m });
                e.injected_events.push(egui::Event::Key { key, physical_key: Some(key), pressed: false, repeat: false, modifiers: m });
                if sup {
                    e.injected_events.push(egui::Event::Key {
                        key: egui::Key::SuperLeft,
                        physical_key: Some(egui::Key::SuperLeft),
                        pressed: false,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                e.ctx.request_repaint();
            })
        })?,
    )?;
    debug.set(
        "text",
        lua.create_function(|_, t: String| {
            ed(|e| {
                e.injected_events.push(egui::Event::Text(t));
                e.ctx.request_repaint();
            })
        })?,
    )?;
    // Raw pointer input for tests: mouse_move(x, y), mouse_button(x, y, "left"|"right"|"middle", pressed, mods).
    // What the *Log* page has selected.
    debug.set("log_selected", lua.create_function(|_, ()| ed(|e| {
        let id = e.current_buffer();
        e.with_buffer_as::<crate::log_view::LogBuffer, _>(id, |b, _| b.selected()).flatten()
    }))?)?;
    debug.set("mouse_move", lua.create_function(|_, (x, y): (f32, f32)| ed(|e| {
        e.injected_events.push(egui::Event::PointerMoved(egui::pos2(x, y)));
        e.ctx.request_repaint();
    }))?)?;
    // A wheel or trackpad scroll under the pointer: positive moves the content down (back in a chat).
    debug.set("wheel", lua.create_function(|_, (dy, dx, mods): (f32, Option<f32>, Option<Vec<String>>)| {
        let mut m = egui::Modifiers::NONE;
        for x in mods.unwrap_or_default() {
            match x.as_str() {
                "alt" => m.alt = true,
                "shift" => m.shift = true,
                "ctrl" => m.ctrl = true,
                "cmd" => {
                    m.mac_cmd = cfg!(target_os = "macos");
                    m.command = true;
                }
                _ => {}
            }
        }
        ed(|e| {
            e.injected_events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(dx.unwrap_or(0.0), dy),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: m,
            });
            e.ctx.request_repaint();
        })
    })?)?;
    debug.set("mouse_button", lua.create_function(|_, (x, y, button, pressed, mods): (f32, f32, String, bool, Option<Vec<String>>)| {
        let button = match button.as_str() {
            "right" => egui::PointerButton::Secondary,
            "middle" => egui::PointerButton::Middle,
            _ => egui::PointerButton::Primary,
        };
        let mut m = egui::Modifiers::NONE;
        for x in mods.unwrap_or_default() {
            match x.as_str() {
                "alt" => m.alt = true,
                "shift" => m.shift = true,
                "ctrl" => m.ctrl = true,
                "cmd" => {
                    m.mac_cmd = cfg!(target_os = "macos");
                    m.command = true;
                }
                _ => {}
            }
        }
        ed(|e| {
            e.injected_events.push(egui::Event::PointerButton { pos: egui::pos2(x, y), button, pressed, modifiers: m });
            e.ctx.request_repaint();
        })
    })?)?;
    // Drop targets drawn last frame: {kind = "window"|"tabs"|"workspace", name?, x, y, w, h, tabs?}.
    debug.set("drop_targets", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            let rect = |r: &egui::Rect| json!({"x": r.min.x, "y": r.min.y, "w": r.width(), "h": r.height()});
            e.drop_targets
                .iter()
                .map(|t| match t {
                    crate::mouse::DropTarget::Window(w, r) => json!({"kind": "window", "id": crate::editor::window_id_to_u64(*w), "rect": rect(r)}),
                    crate::mouse::DropTarget::Tabs { rect: r, tabs, .. } => json!({"kind": "tabs", "rect": rect(r), "tabs": tabs.iter().map(rect).collect::<Vec<_>>()}),
                    crate::mouse::DropTarget::Workspace(n, r) => json!({"kind": "workspace", "name": n, "rect": rect(r)}),
                })
                .collect::<Vec<_>>()
        })?;
        lua_of(lua, &v)
    })?)?;
    // Sidebar rows drawn last frame: {kind, id|path, x, y, w, h}.
    debug.set("sidebar_rows", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            e.sidebar
                .rows
                .iter()
                .zip(&e.sidebar.row_rects)
                .map(|(row, r)| {
                    let mut o = match row {
                        crate::sidebar::RowRef::Pinned(pin) => json!({"kind": "pin", "machine": pin.machine, "id": pin.id}),
                        crate::sidebar::RowRef::Item(id) => json!({"kind": "buffer", "id": buffer_id_to_u64(*id)}),
                        crate::sidebar::RowRef::Project(p) => json!({"kind": "project", "path": p.to_string_lossy()}),
                        crate::sidebar::RowRef::Worktree(p) => json!({"kind": "worktree", "path": p.to_string_lossy()}),
                        crate::sidebar::RowRef::Session(p) => json!({"kind": "session", "path": p.to_string_lossy()}),
                    };
                    o["x"] = json!(r.min.x);
                    o["y"] = json!(r.min.y);
                    o["w"] = json!(r.width());
                    o["h"] = json!(r.height());
                    o
                })
                .collect::<Vec<_>>()
        })?;
        lua_of(lua, &v)
    })?)?;
    // Where the chat's composer controls are: {model = {x, y, w, h}, thinking = ..., send = ...}.
    // The notifications sent (to the desktop or not: notify-backend), oldest first.
    debug.set("notifications", lua.create_function(|lua, ()| lua_of(lua, &crate::notify::sent()))?)?;
    // Active cursor trail state: {active, opacity, target = {x,y,w,h}, corners = {{x,y},...}} or nil.
    debug.set("cursor_trail", lua.create_function(|lua, ()| {
        let v = crate::cursor_trail::debug_state().map(|s| {
            json!({
                "active": s.active,
                "opacity": s.opacity,
                "target": {"x": s.target.min.x, "y": s.target.min.y, "w": s.target.width(), "h": s.target.height()},
                "corners": s.corners.iter().map(|p| json!({"x": p.x, "y": p.y})).collect::<Vec<_>>(),
            })
        }).unwrap_or(Value::Null);
        lua_of(lua, &v)
    })?)?;
    // Whether the window has the keyboard (the system's focus), as notify-when reads it.
    debug.set("focused", lua.create_function(|_, ()| ed(|e| e.ctx.input(|i| i.viewport().focused.unwrap_or(true))))?)?;
    debug.set("composer", lua.create_function(|lua, id: Option<u64>| {
        let v = ed(|e| {
            let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
            e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| {
                let mut o = serde_json::Map::new();
                for (name, r) in &c.composer_hits {
                    o.insert(name.to_string(), json!({"x": r.min.x, "y": r.min.y, "w": r.width(), "h": r.height()}));
                }
                Value::Object(o)
            })
            // The diff page's controls, the same way.
            .or_else(|| {
                e.with_buffer_as::<crate::diff::view::DiffBuffer, _>(id, |b, _| {
                    Value::Object(b.hits.iter().map(|(name, r)| (name.clone(), json!({"x": r.min.x, "y": r.min.y, "w": r.width(), "h": r.height()}))).collect())
                })
            })
            // The log page's controls, the same way.
            .or_else(|| {
                e.with_buffer_as::<crate::log_view::LogBuffer, _>(id, |b, _| {
                    Value::Object(b.hits.iter().map(|(name, r)| (name.clone(), json!({"x": r.min.x, "y": r.min.y, "w": r.width(), "h": r.height()}))).collect())
                })
            })
        })?;
        lua_of(lua, &v)
    })?)?;
    // The open prompt's visible candidates, best first: {label, detail}.
    debug.set("candidates", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            e.minibuffer.as_ref().map(|m| m.filtered.iter().map(|(i, p)| {
                let c = &m.candidates[*i];
                // What matched, as drawn highlighted: in the label, and in the detail.
                let n = c.label.chars().count();
                let lit = |s: &str, off: usize| s.chars().enumerate().filter(|(j, _)| p.contains(&(j + off))).map(|(_, ch)| ch).collect::<String>();
                json!({"label": c.label, "detail": c.detail, "checked": c.checked, "section": c.section, "matched": lit(&c.label, 0), "matched_detail": lit(&c.detail, n)})
            }).collect::<Vec<_>>()).unwrap_or_default()
        })?;
        lua_of(lua, &v)
    })?)?;
    // Durations of recent frames in ms, newest last (input, logic and drawing).
    debug.set("frame_times", lua.create_function(|_, ()| ed(|e| e.frame_times.iter().copied().collect::<Vec<f32>>()))?)?;
    // How many times a project root was looked up on disk (nothing should do it every frame).
    debug.set("project_lookups", lua.create_function(|_, ()| Ok(crate::project::lookups()))?)?;
    // Recent slow frames (perf-slow-frame-ms): {ms, parts = {{name, ms}, ...}}, newest last.
    debug.set("slow_frames", lua.create_function(|lua, ()| {
        let v = ed(|e| json!(e.slow_frames.iter().map(|(ms, parts)| json!({"ms": ms, "parts": parts.iter().map(|(n, t)| json!([n, t])).collect::<Vec<_>>()})).collect::<Vec<_>>()))?;
        lua_of(lua, &v)
    })?)?;
    // Frames drawn so far: injected input takes effect in the next frame, so a test waits for
    // this to grow instead of guessing a delay.
    debug.set("frames", lua.create_function(|_, ()| ed(|e| e.frames_drawn))?)?;
    // cache_age(buf, seconds): pretend the chat's last response ended that long ago (cache expiry).
    debug.set("cache_age", lua.create_function(|_, (id, secs): (u64, f64)| {
        ed(|e| {
            let id = buffer_id_from_u64(id);
            // The chat's node keeps its cache's clock; what it then says comes back as usual.
            let node = e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| (c.node.machine.clone(), c.chat_id()));
            if let Some((machine, chat)) = node {
                crate::remote::send(e, &machine, serpis_proto::wire::Request::AgeCache { chat, secs });
            }
        })
    })?)?;
    // Record views' scroll positions as they are drawn: trace_scroll(true) starts, then
    // trace_scroll() returns {{t, y}} and stops.
    debug.set("trace_scroll", lua.create_function(|lua, on: Option<bool>| {
        let mut t = crate::text::SCROLL_TRACE.lock().unwrap();
        if on == Some(true) {
            *t = Some(Vec::new());
            return Ok(LuaValue::Nil);
        }
        let v: Vec<Value> = t.take().unwrap_or_default().into_iter().map(|(time, y)| json!([time, y])).collect();
        lua_of(lua, &v)
    })?)?;
    // Where text position (line, col) (1-based) of the focused buffer is on screen: {x, y, w, h}.
    // The current chat's transcript lines as drawn: {text, marker, surface, card, bar, scale,
    // links, marks} each.
    debug.set("chat_lines", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            let id = e.current_buffer();
            e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, ed| c.lines_json(ed))
        })?;
        lua_of(lua, &v.unwrap_or(Value::Null))
    })?)?;
    debug.set("chat_hovered_link", lua.create_function(|_, ()| {
        let v = ed(|e| {
            let id = e.current_buffer();
            e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| c.hovered_link())
        })?;
        Ok(v.flatten())
    })?)?;
    debug.set("cell_rect", lua.create_function(|lua, (line, col): (usize, usize)| {
        let v = ed(|e| e.with_surface(|s, _| s.screen_rect(crate::text::Pos::new(line.saturating_sub(1), col.saturating_sub(1)))).flatten())?;
        lua_of(lua, &v.map(|r| json!({"x": r.min.x, "y": r.min.y, "w": r.width(), "h": r.height()})).unwrap_or(Value::Null))
    })?)?;
    // The focused buffer's selection as text (what copying takes), or nil.
    debug.set("selection", lua.create_function(|_, ()| {
        ed(|e| {
            let sel = crate::packages::vim::selection(e)?;
            e.with_surface(|s, _| s.text_range(sel.0, sel.1))
        })
    })?)?;
    // Files dropped on the window at (x, y), as from Finder: debug.drop_files({paths}, x?, y?).
    debug.set("drop_files", lua.create_function(|_, (paths, x, y): (Vec<String>, Option<f32>, Option<f32>)| {
        let at = x.zip(y).map(|(x, y)| egui::pos2(x, y));
        ed(|e| e.drop_files(paths.iter().map(|p| crate::expand_home(p)).collect(), at))
    })?)?;
    // Paste PNG bytes from a file as if it were an image on the clipboard.
    debug.set("paste_image", lua.create_function(|_, path: String| {
        let png = std::fs::read(crate::expand_home(&path)).map_err(|e| mlua::Error::runtime(e.to_string()))?;
        ed(|e| e.paste_image(&png))
    })?)?;
    // Cmd-C / Cmd-X as the platform delivers them on macOS: egui-winit turns the key press into
    // a Copy (Cut) event, never a key event.
    debug.set("copy", lua.create_function(|_, cut: Option<bool>| ed(|e| {
        e.injected_events.push(if cut == Some(true) { egui::Event::Cut } else { egui::Event::Copy });
        e.ctx.request_repaint();
    }))?)?;
    // The test clipboard's text (UI tests never touch the system one), nil when empty; with
    // `text`, set it first, as another app copying does.
    debug.set("clipboard", lua.create_function(|_, text: Option<String>| {
        if let Some(t) = text {
            crate::clipboard::set(&t);
        }
        Ok(crate::clipboard::get())
    })?)?;
    // Yank flashes showing in the focused buffer: {start = {line, col}, end = {line, col}
    // (1-based, end exclusive), rects = {{x, y, w, h}}} where they paint.
    debug.set("flashes", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            let id = e.current_buffer();
            let flashes: Vec<_> = e.flashes.iter().filter(|f| f.buffer == id && f.born.elapsed() < f.duration).map(|f| (f.start, f.end)).collect();
            e.with_surface(|s, _| {
                flashes
                    .iter()
                    .map(|(a, b)| {
                        let rects: Vec<_> = crate::ui::region_rects(s, *a, *b).iter().map(|r| json!({"x": r.min.x, "y": r.min.y, "w": r.width(), "h": r.height()})).collect();
                        json!({"start": [a.line + 1, a.col + 1], "end": [b.line + 1, b.col + 1], "rects": rects})
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
        })?;
        lua_of(lua, &json!(v))
    })?)?;
    // The focused buffer's selection as {start = {line, col}, end = {line, col}} (1-based, end
    // exclusive, what copying takes), or nil.
    debug.set("selection_range", lua.create_function(|lua, ()| {
        let v = ed(crate::packages::vim::selection)?;
        lua_of(lua, &v.map(|(a, b)| json!({"start": [a.line + 1, a.col + 1], "end": [b.line + 1, b.col + 1]})).unwrap_or(Value::Null))
    })?)?;
    // What serpis copied last (the newest of its kill ring), nil before anything is.
    debug.set("copied", lua.create_function(|_, ()| ed(|e| e.kill_ring.last().cloned()))?)?;
    debug.set("paste", lua.create_function(|_, text: String| ed(|e| e.handle_paste(&text)))?)?;
    // Terminal images drawn last frame (Kitty graphics): {cell = {w, h}, images = {{id, x, y, w, h}}}.
    debug.set("terminal_images", lua.create_function(|lua, id: Option<u64>| {
        let v = ed(|e| {
            let id = id.map(buffer_id_from_u64).unwrap_or(e.current_buffer());
            e.with_buffer_as::<crate::buffers::terminal::TerminalBuffer, _>(id, |t, _| {
                let images: Vec<Value> = t.images.drawn.iter().map(|(i, r)| json!({"id": i, "x": r.min.x, "y": r.min.y, "w": r.width(), "h": r.height()})).collect();
                json!({"cell": {"w": t.cell_size().x, "h": t.cell_size().y}, "images": images})
            })
        })?;
        lua_of(lua, &v.unwrap_or(Value::Null))
    })?)?;
    // Where a named control was drawn last frame: {x, y, w, h} or nil ("sidebar-toggle").
    debug.set("rect", lua.create_function(|lua, name: String| {
        let v = ed(|e| e.debug_rects.get(&name).map(|r| json!({"x": r.min.x, "y": r.min.y, "w": r.width(), "h": r.height()})))?;
        lua_of(lua, &v.unwrap_or(Value::Null))
    })?)?;
    // The current chat's composer: {text, line, col, anchor = {line, col}?, focus = "prompt"|"transcript"}
    // (positions 1-based, within the composer).
    debug.set("composer_state", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            let id = e.current_buffer();
            e.with_buffer_as::<crate::buffers::chat::ChatBuffer, _>(id, |c, _| {
                use crate::text::TextSurface;
                let p = c.prompt.cursor();
                json!({
                    "text": c.prompt.text(),
                    "line": p.line + 1,
                    "col": p.col + 1,
                    "anchor": c.prompt.anchor().map(|a| json!({"line": a.line + 1, "col": a.col + 1})),
                    "focus": if c.focus == crate::buffers::chat::Focus::Prompt { "prompt" } else { "transcript" },
                    "block": c.prompt.view.block.or(c.view.block).map(|r| json!({"x": r.min.x, "y": r.min.y, "w": r.width(), "h": r.height()})),
                })
            })
        })?;
        lua_of(lua, &v.unwrap_or(Value::Null))
    })?)?;
    // The open prompt's text, or nil.
    debug.set("minibuffer", lua.create_function(|_, ()| ed(|e| e.minibuffer.as_ref().map(|m| m.prompt.clone())))?)?;
    // The open prompt's preview: {layout, buffer = id?, title?, lines = n?} (nil: none shown).
    debug.set("preview", lua.create_function(|lua, ()| {
        let v = ed(|e| {
            let wide = e.minibuffer.as_ref().map(|m| m.preview.wide).unwrap_or(true);
            e.preview_shown(wide).map(|(p, l)| match p {
                crate::minibuffer::Preview::Buffer(id) => json!({"layout": l.as_str(), "buffer": buffer_id_to_u64(id)}),
                crate::minibuffer::Preview::Text { title, lines } => json!({"layout": l.as_str(), "title": title, "lines": lines.len()}),
            })
        })?;
        lua_of(lua, &v.unwrap_or(Value::Null))
    })?)?;
    debug.set("minibuffer_input", lua.create_function(|_, ()| ed(|e| e.minibuffer.as_ref().map(|m| m.input.text())))?)?;
    debug.set("dragging", lua.create_function(|_, ()| ed(|e| e.drag.is_some()))?)?;
    debug.set("quit", lua.create_function(|_, ()| {
        ed(|e| {
            e.quit_requested = true;
            e.ctx.request_repaint();
        })
    })?)?;
    debug.set("messages", lua.create_function(|_, ()| ed(|e| e.messages.clone()))?)?;
    s.set("debug", debug)?;
    Ok(s)
}

thread_local! {
    static DEFERRED: std::cell::RefCell<(std::collections::HashMap<u64, (Lua, Function)>, u64)> = std::cell::RefCell::new((Default::default(), 0));
}

/// Run a Lua file once (e.g. `SERPIS_TEST_SCRIPT`).
pub fn run_file(ed: &mut Editor, path: &std::path::Path) {
    let Some(lua) = ed.lua.as_ref().map(|l| l.lua.clone()) else { return };
    match std::fs::read_to_string(path) {
        Ok(code) => {
            if let Err(e) = with_editor_ptr(ed, || lua.load(&code).set_name(path.to_string_lossy()).exec()) {
                ed.error(format!("{}: {e}", path.display()));
            }
        }
        Err(e) => ed.error(format!("{}: {e}", path.display())),
    }
}

/// Lua functions are not `Send`; scheduled callbacks only ever run back on the UI thread.
struct SendPtr(Box<(Lua, Function)>);
unsafe impl Send for SendPtr {}

fn parse_hex(s: &str) -> Option<egui::Color32> {
    let s = s.trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(s, 16).ok()?;
    Some(egui::Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

fn watch(dir: &std::path::Path, ctx: egui::Context) -> (Option<notify::RecommendedWatcher>, mpsc::Receiver<()>) {
    use notify::Watcher;
    let (tx, rx) = mpsc::channel();
    let w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            if ev.paths.iter().any(|p| p.extension().is_some_and(|e| e == "lua")) && !matches!(ev.kind, notify::EventKind::Access(_)) {
                if tx.send(()).is_ok() {
                    ctx.request_repaint();
                }
            }
        }
    })
    .ok()
    .and_then(|mut w| w.watch(dir, notify::RecursiveMode::Recursive).ok().map(|_| w));
    (w, rx)
}

/// (Re)create the Lua state and run `init.lua`.
pub fn reload(ed: &mut Editor) {
    ed.config_load_begin();
    run_config(ed);
    ed.config_load_end();
}

fn run_config(ed: &mut Editor) {
    ed.remove_owner(OWNER);
    let dir = crate::config_dir();
    let init: PathBuf = dir.join("init.lua");
    if !init.exists() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&init, DEFAULT_INIT);
    }
    let lua = Lua::new();
    let setup = || -> mlua::Result<()> {
        let package: Table = lua.globals().get("package")?;
        let path: String = package.get("path")?;
        package.set("path", serpis_chat::config::package_path(&dir, &path))?;
        lua.globals().set("serpis", api(&lua)?)?;
        Ok(())
    };
    if let Err(e) = setup() {
        ed.error(format!("lua setup: {e}"));
        return;
    }
    // The watcher (config-auto-reload) is made by poll_reload, and kept across reloads.
    let (watcher, rx, retired) = match ed.lua.take() {
        Some(mut old) => {
            old.retired.push(old.lua);
            (old._watcher, old.rx, old.retired)
        }
        None => (None, mpsc::channel().1, Vec::new()),
    };
    ed.lua = Some(LuaRuntime {
        lua: lua.clone(),
        retired,
        rx,
        _watcher: watcher,
        changed_at: None,
        stamp: config_stamp(&dir),
    });
    let code = match std::fs::read_to_string(&init) {
        Ok(c) => c,
        Err(e) => {
            ed.error(format!("reading {}: {e}", init.display()));
            return;
        }
    };
    let r = with_editor_ptr(ed, || lua.load(&code).set_name(init.to_string_lossy()).exec());
    if let Err(e) = &r {
        ed.error(format!("init.lua: {e}"));
    }
    // Extensions run even when init.lua failed, each on its own: one broken file never stops
    // the rest.
    let disabled: Vec<String> = ed.var("extensions-disabled").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
    let mut loaded = Vec::new();
    for (name, path) in extensions(&dir) {
        if disabled.contains(&name) {
            continue;
        }
        let code = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                ed.error(format!("extension {name}: {e}"));
                continue;
            }
        };
        match with_editor_ptr(ed, || lua.load(&code).set_name(path.to_string_lossy()).exec()) {
            Ok(()) => loaded.push(name),
            Err(e) => ed.error(format!("extension {name}: {e}")),
        }
    }
    ed.loaded_extensions = loaded;
    crate::remote::config_reloaded(ed);
    ed.run_hook("config-loaded", &Value::Null);
    if r.is_ok() {
        ed.message(format!("Loaded {}", init.display()));
    }
}

pub use serpis_chat::config::extensions;

/// Debounced hot reload when config files change, with config-auto-reload on. Off (the
/// default), nothing watches the config: it reloads on reload-config only.
pub fn poll_reload(ed: &mut Editor) {
    let on = ed.var("config-auto-reload").and_then(Value::as_bool).unwrap_or(false);
    let ctx = ed.ctx.clone();
    let Some(rt) = ed.lua.as_mut() else { return };
    if !on {
        if rt._watcher.is_some() {
            rt._watcher = None;
            rt.rx = mpsc::channel().1;
            rt.changed_at = None;
        }
        return;
    }
    if rt._watcher.is_none() {
        let (w, rx) = watch(&crate::config_dir(), ctx);
        rt._watcher = w;
        rt.rx = rx;
    }
    while rt.rx.try_recv().is_ok() {
        rt.changed_at = Some(Instant::now());
    }
    if rt.changed_at.is_some_and(|t| t.elapsed() > Duration::from_millis(150)) {
        rt.changed_at = None;
        // Ignore events that do not change what would be loaded (late or duplicate events).
        if config_stamp(&crate::config_dir()) != rt.stamp {
            reload(ed);
        }
    } else if rt.changed_at.is_some() {
        ed.ctx.request_repaint_after(Duration::from_millis(160));
    }
}

/// A prompt's candidate from Lua's {label, value?, detail?, checked?, section?}.
fn candidate_of(t: &Table) -> mlua::Result<crate::minibuffer::Candidate> {
    let label: String = t.get("label")?;
    let value: Option<String> = t.get("value")?;
    let detail: Option<String> = t.get("detail")?;
    let mut c = crate::minibuffer::Candidate::new(label.clone()).value(value.unwrap_or(label)).detail(detail.unwrap_or_default());
    c.checked = t.get("checked")?;
    c.section = t.get("section")?;
    // More that finds it when typed (a project, a branch): each word matches within one field.
    c.search = t.get::<Option<Vec<String>>>("fields")?.unwrap_or_default().join("\n");
    Ok(c)
}
