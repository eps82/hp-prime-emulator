//! `ppl serve`: interactive headless streaming backend for embedded UIs
//! (e.g. the VS Code HP Prime calculator side panel).
//!
//! Speaks newline-delimited JSON over stdin/stdout:
//! - Inbound: `run`, `stop`, `key`, `touch`, `dialog_reply`, `quit`
//! - Outbound: `ready`, `started`, `frame` (base64 PNG), `print`, `dialog`, `finished`

use std::collections::{HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Args;
use ppl_compiler::{CompileOptions, compile_source};
use ppl_graphics::Grob;
use ppl_graphics::text::render_terminal;
use ppl_vm::error::{ErrorKind, RuntimeError};
use ppl_vm::host::{Dialog, DialogResult, Host, MouseContact, MouseKind, MouseState, Touch};
use ppl_vm::{AngleMode, Limits, Machine, Settings};
use serde_json::{Value as Json, json};

use super::common::{self, exit};

#[derive(Args, Debug, Default)]
pub struct ServeOpts {}

const WAIT_SLICE: Duration = Duration::from_millis(50);
const FRAME_INTERVAL: Duration = Duration::from_millis(33); // ~30 fps cap

pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(crate) fn grob_to_png_base64(grob: &Grob) -> Option<String> {
    let mut buf = Vec::with_capacity(16 * 1024);
    grob.write_png(&mut buf).ok()?;
    Some(encode_base64(&buf))
}

struct SharedInput {
    key_queue: VecDeque<i64>,
    held_keys: HashSet<i64>,
    touch: Option<Touch>,
    mouse_origin: Option<(i16, i16)>,
    mouse_state: MouseState,
    dialog_reply: Option<DialogResult>,
}

impl Default for SharedInput {
    fn default() -> Self {
        Self {
            key_queue: VecDeque::new(),
            held_keys: HashSet::new(),
            touch: None,
            mouse_origin: None,
            mouse_state: MouseState::default(),
            dialog_reply: None,
        }
    }
}

struct SessionSync {
    input: Mutex<SharedInput>,
    wake: Condvar,
    interrupt: Arc<AtomicBool>,
    stdout: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl SessionSync {
    fn new(stdout: Arc<Mutex<Box<dyn Write + Send>>>) -> Arc<Self> {
        Arc::new(Self {
            input: Mutex::new(SharedInput::default()),
            wake: Condvar::new(),
            interrupt: Arc::new(AtomicBool::new(false)),
            stdout,
        })
    }

    fn emit(&self, msg: &Json) {
        if let Ok(mut out) = self.stdout.lock()
            && let Ok(line) = serde_json::to_string(msg)
        {
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }

    fn cancel(&self) {
        self.interrupt.store(true, Ordering::Release);
        self.wake.notify_all();
    }

    fn reset_for_run(&self) {
        self.interrupt.store(false, Ordering::Release);
        if let Ok(mut guard) = self.input.lock() {
            guard.key_queue.clear();
            guard.held_keys.clear();
            guard.touch = None;
            guard.mouse_origin = None;
            guard.mouse_state = MouseState::default();
            guard.dialog_reply = None;
        }
    }
}

struct StreamHost {
    sync: Arc<SessionSync>,
    start_time: Instant,
    last_frame_sent: Option<Instant>,
    last_screen: Grob,
    terminal_lines: Vec<String>,
    dirty: bool,
}

impl StreamHost {
    fn new(sync: Arc<SessionSync>) -> Self {
        Self {
            sync,
            start_time: Instant::now(),
            last_frame_sent: None,
            last_screen: Grob::screen(),
            terminal_lines: Vec::new(),
            dirty: false,
        }
    }

    fn check_interrupted(&self) -> Result<(), RuntimeError> {
        if self.sync.interrupt.load(Ordering::Acquire) {
            Err(RuntimeError::new(ErrorKind::Interrupted, "stopped by user"))
        } else {
            Ok(())
        }
    }

    fn emit_frame(&mut self, force: bool) {
        if !force && !self.dirty {
            return;
        }
        let now = Instant::now();
        if !force
            && let Some(prev) = self.last_frame_sent
            && now.duration_since(prev) < FRAME_INTERVAL
        {
            return;
        }
        if let Some(b64) = grob_to_png_base64(&self.last_screen) {
            self.sync.emit(&json!({
                "type": "frame",
                "png": b64,
            }));
            self.last_frame_sent = Some(now);
            self.dirty = false;
        }
    }
}

impl Host for StreamHost {
    fn print(&mut self, text: &str) {
        self.terminal_lines.push(text.to_owned());
        self.sync.emit(&json!({
            "type": "print",
            "text": text,
        }));
    }

    fn clear_terminal(&mut self) {
        self.terminal_lines.clear();
    }

    fn present(&mut self, screen: &Grob, terminal: Option<&[String]>) {
        if let Some(lines) = terminal {
            self.last_screen = render_terminal(lines);
        } else {
            self.last_screen = screen.clone();
        }
        self.dirty = true;
        self.emit_frame(false);
    }

    fn poll_key(&mut self) -> Result<Option<i64>, RuntimeError> {
        self.check_interrupted()?;
        self.emit_frame(false);
        let mut guard = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.key_queue.pop_front())
    }

    fn is_key_down(&mut self, key: i64) -> Result<bool, RuntimeError> {
        self.check_interrupted()?;
        let guard = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.held_keys.contains(&key))
    }

    fn wait_key(&mut self, timeout_s: Option<f64>) -> Result<Option<i64>, RuntimeError> {
        self.emit_frame(true);
        let deadline = timeout_s.map(|s| Instant::now() + Duration::from_secs_f64(s.max(0.0)));
        let mut guard = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.sync.interrupt.load(Ordering::Acquire) {
                return Err(RuntimeError::new(ErrorKind::Interrupted, "stopped by user"));
            }
            if let Some(k) = guard.key_queue.pop_front() {
                return Ok(Some(k));
            }
            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    return Ok(None);
                }
                let slice = (dl - now).min(WAIT_SLICE);
                let (g, _) = self
                    .sync
                    .wake
                    .wait_timeout(guard, slice)
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
            } else {
                let (g, _) = self
                    .sync
                    .wake
                    .wait_timeout(guard, WAIT_SLICE)
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
            }
        }
    }

    fn sleep(&mut self, seconds: f64) -> Result<(), RuntimeError> {
        self.emit_frame(false);
        if seconds <= 0.0 {
            return self.check_interrupted();
        }
        let deadline = Instant::now() + Duration::from_secs_f64(seconds);
        let mut guard = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        while Instant::now() < deadline {
            if self.sync.interrupt.load(Ordering::Acquire) {
                return Err(RuntimeError::new(ErrorKind::Interrupted, "stopped by user"));
            }
            let slice = (deadline - Instant::now()).min(WAIT_SLICE);
            let (g, _) = self
                .sync
                .wake
                .wait_timeout(guard, slice)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
        Ok(())
    }

    fn touch(&mut self) -> Result<Option<Touch>, RuntimeError> {
        self.check_interrupted()?;
        let guard = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.touch)
    }

    fn mouse_state(&mut self) -> Result<MouseState, RuntimeError> {
        self.check_interrupted()?;
        let guard = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.mouse_state)
    }

    fn dialog(&mut self, dialog: &Dialog, screen: &Grob) -> Result<DialogResult, RuntimeError> {
        self.last_screen = screen.clone();
        self.emit_frame(true);

        let payload = match dialog {
            Dialog::Message { text } => json!({
                "type": "dialog",
                "kind": "message",
                "text": text,
            }),
            Dialog::MessageChoice { text, ok_cancel } => json!({
                "type": "dialog",
                "kind": "message_choice",
                "text": text,
                "ok_cancel": ok_cancel,
            }),
            Dialog::Choose {
                title,
                items,
                current,
            } => json!({
                "type": "dialog",
                "kind": "choose",
                "title": title,
                "items": items,
                "current": current,
            }),
            Dialog::Input {
                title,
                fields,
                error,
                ..
            } => json!({
                "type": "dialog",
                "kind": "input",
                "title": title,
                "error": error,
                "fields": fields.iter().map(|f| json!({
                    "label": f.label,
                    "help": f.help,
                    "current": f.current,
                })).collect::<Vec<_>>(),
            }),
            Dialog::List { title, items, .. } => json!({
                "type": "dialog",
                "kind": "choose",
                "title": title,
                "items": items,
                "current": 0,
            }),
            Dialog::Matrix(_) => {
                return Err(RuntimeError::new(
                    ErrorKind::Unsupported,
                    "EDITMAT dialog is not supported in the embedded panel",
                ));
            }
        };

        {
            let mut guard = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
            guard.dialog_reply = None;
        }
        self.sync.emit(&payload);

        let mut guard = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.sync.interrupt.load(Ordering::Acquire) {
                return Err(RuntimeError::new(ErrorKind::Interrupted, "stopped by user"));
            }
            if let Some(reply) = guard.dialog_reply.take() {
                return Ok(reply);
            }
            let (g, _) = self
                .sync
                .wake
                .wait_timeout(guard, WAIT_SLICE)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    fn now_ms(&mut self) -> f64 {
        self.start_time.elapsed().as_secs_f64() * 1000.0
    }

    fn local_time(&mut self) -> (i64, i64, i64, i64, i64, f64) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let s = (secs % 60) as f64;
        let m = (secs / 60) % 60;
        let h = (secs / 3600) % 24;
        (2026, 1, 1, h, m, s)
    }

    fn interrupt_flag(&self) -> Option<Arc<AtomicBool>> {
        Some(self.sync.interrupt.clone())
    }
}

fn spawn_program(
    sync: Arc<SessionSync>,
    file_path: PathBuf,
    entry_opt: Option<String>,
    args_opt: Option<String>,
    angle: AngleMode,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let file = match common::load_source(Some(&file_path), None) {
            Ok(f) => f,
            Err(e) => {
                sync.emit(&json!({
                    "type": "finished",
                    "status": "error",
                    "error": format!("Failed to read file: {e}"),
                }));
                return;
            }
        };

        let (prog_opt, diags) = compile_source(&file, &CompileOptions::default());
        let Some(prog) = prog_opt else {
            let msg = diags
                .items
                .first()
                .map(|d| {
                    let lc = file.line_col(d.span.start);
                    format!("Line {}:{}: {}", lc.line, lc.col, d.message)
                })
                .unwrap_or_else(|| "Compilation failed".to_owned());
            sync.emit(&json!({
                "type": "finished",
                "status": "error",
                "error": msg,
            }));
            return;
        };

        let stem = file_path.file_stem().and_then(|s| s.to_str());
        let entry = match common::pick_entry(&prog, entry_opt.as_deref(), stem) {
            Ok(e) => e,
            Err(e) => {
                sync.emit(&json!({
                    "type": "finished",
                    "status": "error",
                    "error": e,
                }));
                return;
            }
        };

        let settings = Settings {
            angle,
            ..Settings::default()
        };
        let parsed_args = match common::parse_args(args_opt.as_deref(), &settings) {
            Ok(a) => a,
            Err(e) => {
                sync.emit(&json!({
                    "type": "finished",
                    "status": "error",
                    "error": e,
                }));
                return;
            }
        };

        sync.emit(&json!({
            "type": "started",
            "program": file.name,
            "entry": entry,
        }));

        let host = StreamHost::new(sync.clone());
        let limits = Limits {
            max_time: None,
            max_steps: None,
            ..Limits::default()
        };
        let mut machine = Machine::new(Rc::new(prog), Box::new(host), settings, limits);
        let result = machine.call_function(&entry, parsed_args);

        // Always flush the final G0 screen (or terminal if terminal output was printed).
        let final_grob = if !machine.terminal.is_empty() && machine.grob(0).is_none() {
            render_terminal(&machine.terminal)
        } else if let Some(g0) = machine.grob(0) {
            g0.clone()
        } else {
            Grob::screen()
        };
        if let Some(b64) = grob_to_png_base64(&final_grob) {
            sync.emit(&json!({ "type": "frame", "png": b64 }));
        }

        match result {
            Ok(val) => {
                sync.emit(&json!({
                    "type": "finished",
                    "status": "ok",
                    "value": val.display(machine.settings.format()),
                }));
            }
            Err(e) if e.kind == ErrorKind::Interrupted => {
                sync.emit(&json!({
                    "type": "finished",
                    "status": "cancelled",
                }));
            }
            Err(e) => {
                sync.emit(&json!({
                    "type": "finished",
                    "status": "error",
                    "error": e.to_string(),
                }));
            }
        }
    })
}

pub fn run(_opts: ServeOpts) -> u8 {
    let stdout: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(io::stdout())));
    let sync = SessionSync::new(stdout);
    sync.emit(&json!({ "type": "ready" }));

    let mut worker: Option<std::thread::JoinHandle<()>> = None;
    let stdin = io::stdin();
    let reader = BufReader::new(stdin.lock());

    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Json>(trimmed) else {
            continue;
        };
        let ty = msg.get("type").and_then(Json::as_str).unwrap_or("");
        match ty {
            "run" => {
                if let Some(handle) = worker.take() {
                    sync.cancel();
                    let _ = handle.join();
                }
                sync.reset_for_run();
                if let Some(file) = msg.get("file").and_then(Json::as_str) {
                    let entry = msg
                        .get("entry")
                        .and_then(Json::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let args = msg
                        .get("args")
                        .and_then(Json::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let angle = match msg
                        .get("angle")
                        .and_then(Json::as_str)
                        .unwrap_or("rad")
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "deg" => AngleMode::Degrees,
                        "grad" => AngleMode::Gradians,
                        _ => AngleMode::Radians,
                    };
                    worker = Some(spawn_program(
                        sync.clone(),
                        PathBuf::from(file),
                        entry,
                        args,
                        angle,
                    ));
                }
            }
            "stop" => {
                if let Some(handle) = worker.take() {
                    sync.cancel();
                    let _ = handle.join();
                }
            }
            "key" => {
                if let Some(code) = msg.get("code").and_then(Json::as_i64) {
                    let down = msg.get("down").and_then(Json::as_bool).unwrap_or(true);
                    let mut guard = sync.input.lock().unwrap_or_else(|e| e.into_inner());
                    if down {
                        guard.held_keys.insert(code);
                        guard.key_queue.push_back(code);
                    } else {
                        guard.held_keys.remove(&code);
                    }
                    sync.wake.notify_all();
                }
            }
            "touch" => {
                let down = msg.get("down").and_then(Json::as_bool).unwrap_or(false);
                let x = msg.get("x").and_then(Json::as_i64).unwrap_or(0).clamp(0, 319);
                let y = msg.get("y").and_then(Json::as_i64).unwrap_or(0).clamp(0, 239);
                let mut guard = sync.input.lock().unwrap_or_else(|e| e.into_inner());
                if down {
                    guard.touch = Some(Touch { x, y });
                    let (ox, oy, kind) = match guard.mouse_origin {
                        Some((ox, oy)) => (ox, oy, MouseKind::Drag),
                        None => {
                            guard.mouse_origin = Some((x as i16, y as i16));
                            (x as i16, y as i16, MouseKind::New)
                        }
                    };
                    guard.mouse_state = MouseState {
                        pointers: [
                            Some(MouseContact {
                                x: x as i16,
                                y: y as i16,
                                origin_x: ox,
                                origin_y: oy,
                                kind,
                            }),
                            None,
                        ],
                    };
                } else {
                    guard.touch = None;
                    guard.mouse_origin = None;
                    guard.mouse_state = MouseState::default();
                }
                sync.wake.notify_all();
            }
            "dialog_reply" => {
                let cancelled = msg
                    .get("cancelled")
                    .and_then(Json::as_bool)
                    .unwrap_or(false);
                let reply = if cancelled {
                    DialogResult::Cancelled
                } else if let Some(choice) = msg.get("choice").and_then(Json::as_u64) {
                    DialogResult::Chosen(choice as usize)
                } else if let Some(vals) = msg.get("values").and_then(Json::as_array) {
                    DialogResult::Entered(
                        vals.iter()
                            .map(|v| v.as_str().unwrap_or("").to_owned())
                            .collect(),
                    )
                } else {
                    DialogResult::Ok
                };
                let mut guard = sync.input.lock().unwrap_or_else(|e| e.into_inner());
                guard.dialog_reply = Some(reply);
                sync.wake.notify_all();
            }
            "quit" => {
                break;
            }
            _ => {}
        }
    }

    if let Some(handle) = worker.take() {
        sync.cancel();
        let _ = handle.join();
    }
    exit::OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes_correctly() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"HP Prime"), "SFAgUHJpbWU=");
    }

    #[test]
    fn grob_encodes_to_valid_png_base64() {
        let g = Grob::screen();
        let b64 = grob_to_png_base64(&g).expect("png base64");
        assert!(b64.starts_with("iVBORw0KGgo")); // PNG magic header in base64
    }
}
