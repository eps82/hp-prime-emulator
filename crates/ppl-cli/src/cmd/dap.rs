//! `ppl dap`: Debug Adapter Protocol (DAP) server over stdio.
//!
//! Enables native VS Code debugging (gutter breakpoints, Step Over/Into/Out,
//! Call Stack, Locals/Globals Variables view, Watch/Hover evaluation, and live
//! Debug Console output) directly on top of `ppl_vm::Debugger`.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Args;
use ppl_compiler::{CompileOptions, compile_source};
use ppl_graphics::Grob;
use ppl_graphics::text::render_terminal;
use ppl_gui::ide::execution::controller::{DebugCommand, DebugPauseSnapshot, VmBridge};
use ppl_gui::{GuiAppConfig, WorkerConfig, WorkerOutcome, run_gui_session};
use ppl_syntax::{SourceFile, Span};
use ppl_vm::error::{ErrorKind, RuntimeError};
use ppl_vm::host::{Dialog, DialogResult, Host, MouseContact, MouseKind, MouseState, Touch};
use ppl_vm::{
    AngleMode, DebugAction, Debugger, HeadlessHost, Limits, Machine, Settings, Value,
    parse_key_script,
};
use serde_json::{Value as Json, json};

use super::common::{self, exit};
use super::serve::grob_to_png_base64;
use super::stdio_rpc::{read_message, write_message};

#[derive(Args, Debug, Default)]
pub struct DapOpts {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepMode {
    StepIn,
    Next(usize),
    StepOut(usize),
    Continue,
}

fn normalize_path(p: &str) -> String {
    let trimmed = p.trim();
    let canonical = std::fs::canonicalize(trimmed)
        .map(|pb| pb.to_string_lossy().into_owned())
        .unwrap_or_else(|_| trimmed.to_owned());
    let cleaned = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical);
    if cfg!(windows) {
        cleaned.replace('/', "\\").to_ascii_lowercase()
    } else {
        cleaned.to_owned()
    }
}

fn req_source_path(req: &Json) -> Option<String> {
    req.get("arguments")
        .and_then(|a| a.get("source"))
        .and_then(|s| s.get("path"))
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .map(normalize_path)
}

fn should_stop(mode: StepMode, depth: usize) -> bool {
    match mode {
        StepMode::StepIn => true,
        StepMode::Next(target) => depth <= target,
        StepMode::StepOut(target) => depth < target,
        StepMode::Continue => false,
    }
}

struct DapTransport<R: BufRead, W: Write> {
    reader: R,
    writer: W,
    seq: i64,
}

impl<R: BufRead, W: Write> DapTransport<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            seq: 1,
        }
    }

    fn next_seq(&mut self) -> i64 {
        let s = self.seq;
        self.seq += 1;
        s
    }

    fn read(&mut self) -> io::Result<Option<Json>> {
        read_message(&mut self.reader)
    }

    fn send_response(&mut self, req: &Json, success: bool, body: Option<Json>, message: Option<&str>) {
        let req_seq = req.get("seq").and_then(Json::as_i64).unwrap_or(0);
        let command = req.get("command").and_then(Json::as_str).unwrap_or("");
        let mut msg = json!({
            "seq": self.next_seq(),
            "type": "response",
            "request_seq": req_seq,
            "success": success,
            "command": command,
        });
        if let Some(b) = body {
            msg["body"] = b;
        }
        if let Some(m) = message {
            msg["message"] = json!(m);
        }
        let _ = write_message(&mut self.writer, &msg);
    }

    fn send_event(&mut self, event: &str, body: Option<Json>) {
        let mut msg = json!({
            "seq": self.next_seq(),
            "type": "event",
            "event": event,
        });
        if let Some(b) = body {
            msg["body"] = b;
        }
        let _ = write_message(&mut self.writer, &msg);
    }

    fn send_output(&mut self, category: &str, text: &str) {
        self.send_event(
            "output",
            Some(json!({
                "category": category,
                "output": text
            })),
        );
    }
}

struct LaunchConfig {
    program: PathBuf,
    entry: Option<String>,
    args: Option<String>,
    stop_on_entry: bool,
    gui: bool,
    panel: bool,
    angle: AngleMode,
    keys: Option<String>,
    inputs: Vec<String>,
    choices: Vec<usize>,
}

struct DapDebugger<R: BufRead, W: Write> {
    transport: Rc<std::cell::RefCell<DapTransport<R, W>>>,
    source: SourceFile,
    program_path: String,
    breakpoints: BTreeSet<usize>,
    mode: StepMode,
    first_stop_is_entry: bool,
    prev_stmt: Option<(String, usize, usize)>,
    emitted_terminal_lines: usize,
    aborted: Rc<Cell<bool>>,
}

impl<R: BufRead, W: Write> DapDebugger<R, W> {
    fn flush_terminal(&mut self, machine: &Machine) {
        if machine.terminal.len() > self.emitted_terminal_lines {
            let mut tr = self.transport.borrow_mut();
            for line in &machine.terminal[self.emitted_terminal_lines..] {
                tr.send_output("stdout", &format!("{line}\n"));
            }
            self.emitted_terminal_lines = machine.terminal.len();
        }
    }

    fn handle_breakpoints_req(&mut self, req: &Json) {
        let mut verified = Vec::new();
        let req_path = req_source_path(req);
        let matches_program = req_path
            .as_deref()
            .is_none_or(|p| p == normalize_path(&self.program_path));
        if matches_program {
            self.breakpoints.clear();
        }
        if let Some(bps) = req
            .get("arguments")
            .and_then(|a| a.get("breakpoints"))
            .and_then(Json::as_array)
        {
            for bp in bps {
                if let Some(line) = bp.get("line").and_then(Json::as_u64) {
                    let line = line as usize;
                    if line > 0 {
                        if matches_program {
                            self.breakpoints.insert(line);
                        }
                        verified.push(json!({
                            "verified": matches_program,
                            "line": line
                        }));
                    }
                }
            }
        }
        self.transport
            .borrow_mut()
            .send_response(req, true, Some(json!({ "breakpoints": verified })), None);
    }
}

fn find_var(vars: Vec<(String, Value)>, name: &str) -> Option<(String, Value)> {
    vars.into_iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
}

impl<R: BufRead, W: Write> Debugger for DapDebugger<R, W> {
    fn on_statement(
        &mut self,
        machine: &Machine,
        function: &str,
        span: Span,
        depth: usize,
    ) -> DebugAction {
        self.flush_terminal(machine);

        let lc = self.source.line_col(span.start);
        let (line, col) = (lc.line as usize, lc.col as usize);
        let location = (function.to_owned(), line, depth);
        let prev = self.prev_stmt.replace(location.clone());
        let at_breakpoint = self.breakpoints.contains(&line) && prev != Some(location);

        if !at_breakpoint && !should_stop(self.mode, depth) {
            return DebugAction::Continue;
        }

        let reason = if self.first_stop_is_entry {
            self.first_stop_is_entry = false;
            "entry"
        } else if at_breakpoint {
            "breakpoint"
        } else {
            "step"
        };

        self.transport.borrow_mut().send_event(
            "stopped",
            Some(json!({
                "reason": reason,
                "threadId": 1,
                "allThreadsStopped": true
            })),
        );

        let fmt = machine.settings.format();

        loop {
            let next_msg = {
                let mut tr = self.transport.borrow_mut();
                tr.read()
            };
            let Ok(Some(req)) = next_msg else {
                self.aborted.set(true);
                return DebugAction::Abort;
            };

            let cmd = req.get("command").and_then(Json::as_str).unwrap_or("");
            match cmd {
                "threads" => {
                    self.transport.borrow_mut().send_response(
                        &req,
                        true,
                        Some(json!({
                            "threads": [{ "id": 1, "name": "HP Prime VM" }]
                        })),
                        None,
                    );
                }
                "stackTrace" => {
                    let frames = machine.call_stack();
                    let mut dap_frames = Vec::new();
                    for (i, (fname, fspan)) in frames.iter().enumerate() {
                        let (fl, fc) = if i == 0 {
                            (line, col)
                        } else {
                            let flc = self.source.line_col(fspan.start);
                            (flc.line as usize, flc.col as usize)
                        };
                        dap_frames.push(json!({
                            "id": i,
                            "name": format!("{fname}()"),
                            "source": {
                                "name": self.source.name,
                                "path": self.program_path
                            },
                            "line": fl,
                            "column": fc
                        }));
                    }
                    let total = dap_frames.len();
                    self.transport.borrow_mut().send_response(
                        &req,
                        true,
                        Some(json!({
                            "stackFrames": dap_frames,
                            "totalFrames": total
                        })),
                        None,
                    );
                }
                "scopes" => {
                    let frame_id = req
                        .get("arguments")
                        .and_then(|a| a.get("frameId"))
                        .and_then(Json::as_u64)
                        .unwrap_or(0);
                    let locals_ref = frame_id * 2 + 1;
                    let globals_ref = frame_id * 2 + 2;
                    self.transport.borrow_mut().send_response(
                        &req,
                        true,
                        Some(json!({
                            "scopes": [
                                {
                                    "name": "Locals",
                                    "variablesReference": locals_ref,
                                    "expensive": false
                                },
                                {
                                    "name": "Globals",
                                    "variablesReference": globals_ref,
                                    "expensive": false
                                }
                            ]
                        })),
                        None,
                    );
                }
                "variables" => {
                    let vref = req
                        .get("arguments")
                        .and_then(|a| a.get("variablesReference"))
                        .and_then(Json::as_u64)
                        .unwrap_or(0);
                    let mut vars_json = Vec::new();
                    if vref > 0 {
                        let frame_idx = ((vref - 1) / 2) as usize;
                        let is_locals = (vref - 1).is_multiple_of(2);
                        let list = if is_locals {
                            machine.locals(frame_idx)
                        } else {
                            machine.globals_for_frame(frame_idx)
                        };
                        for (name, val) in list {
                            vars_json.push(json!({
                                "name": name,
                                "value": val.display(fmt),
                                "variablesReference": 0
                            }));
                        }
                    }
                    self.transport.borrow_mut().send_response(
                        &req,
                        true,
                        Some(json!({ "variables": vars_json })),
                        None,
                    );
                }
                "evaluate" => {
                    let expr = req
                        .get("arguments")
                        .and_then(|a| a.get("expression"))
                        .and_then(Json::as_str)
                        .unwrap_or("")
                        .trim();
                    let frame_idx = req
                        .get("arguments")
                        .and_then(|a| a.get("frameId"))
                        .and_then(Json::as_u64)
                        .unwrap_or(0) as usize;
                    if let Some((_, val)) = find_var(machine.locals(frame_idx), expr)
                        .or_else(|| find_var(machine.globals_for_frame(frame_idx), expr))
                    {
                        self.transport.borrow_mut().send_response(
                            &req,
                            true,
                            Some(json!({
                                "result": val.display(fmt),
                                "variablesReference": 0
                            })),
                            None,
                        );
                    } else {
                        self.transport.borrow_mut().send_response(
                            &req,
                            false,
                            None,
                            Some(&format!("Variable `{expr}` not found in frame #{frame_idx}")),
                        );
                    }
                }
                "setBreakpoints" => {
                    self.handle_breakpoints_req(&req);
                }
                "continue" => {
                    self.mode = StepMode::Continue;
                    self.transport.borrow_mut().send_response(
                        &req,
                        true,
                        Some(json!({ "allThreadsContinued": true })),
                        None,
                    );
                    return DebugAction::Continue;
                }
                "next" => {
                    self.mode = StepMode::Next(depth);
                    self.transport.borrow_mut().send_response(&req, true, None, None);
                    return DebugAction::Continue;
                }
                "stepIn" => {
                    self.mode = StepMode::StepIn;
                    self.transport.borrow_mut().send_response(&req, true, None, None);
                    return DebugAction::Continue;
                }
                "stepOut" => {
                    self.mode = StepMode::StepOut(depth);
                    self.transport.borrow_mut().send_response(&req, true, None, None);
                    return DebugAction::Continue;
                }
                "disconnect" | "terminate" => {
                    self.transport.borrow_mut().send_response(&req, true, None, None);
                    self.aborted.set(true);
                    return DebugAction::Abort;
                }
                _ => {
                    self.transport.borrow_mut().send_response(&req, true, None, None);
                }
            }
        }
    }
}

fn parse_launch_config(req: &Json) -> Result<LaunchConfig, String> {
    let args = req
        .get("arguments")
        .ok_or_else(|| "missing launch arguments".to_owned())?;
    let program = args
        .get("program")
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "missing `program` path in launch configuration".to_owned())?;
    let entry = args
        .get("entry")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let prog_args = args
        .get("args")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let stop_on_entry = args
        .get("stopOnEntry")
        .and_then(Json::as_bool)
        .unwrap_or(false);
    let gui = args.get("gui").and_then(Json::as_bool).unwrap_or(false);
    let panel = args.get("panel").and_then(Json::as_bool).unwrap_or(false);
    let angle = match args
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
    let keys = args
        .get("keys")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let inputs = args
        .get("inputs")
        .and_then(Json::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Json::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let choices = args
        .get("choices")
        .and_then(Json::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Json::as_u64)
                .map(|n| n as usize)
                .collect()
        })
        .unwrap_or_default();

    Ok(LaunchConfig {
        program,
        entry,
        args: prog_args,
        stop_on_entry,
        gui,
        panel,
        angle,
        keys,
        inputs,
        choices,
    })
}

struct DapWriter<W: Write> {
    writer: W,
    seq: i64,
}

impl<W: Write> DapWriter<W> {
    fn next_seq(&mut self) -> i64 {
        let s = self.seq;
        self.seq += 1;
        s
    }

    fn send_response(&mut self, req: &Json, success: bool, body: Option<Json>, message: Option<&str>) {
        let req_seq = req.get("seq").and_then(Json::as_i64).unwrap_or(0);
        let command = req.get("command").and_then(Json::as_str).unwrap_or("");
        let mut msg = json!({
            "seq": self.next_seq(),
            "type": "response",
            "request_seq": req_seq,
            "success": success,
            "command": command,
        });
        if let Some(b) = body {
            msg["body"] = b;
        }
        if let Some(m) = message {
            msg["message"] = json!(m);
        }
        let _ = write_message(&mut self.writer, &msg);
    }

    fn send_event(&mut self, event: &str, body: Option<Json>) {
        let mut msg = json!({
            "seq": self.next_seq(),
            "type": "event",
            "event": event,
        });
        if let Some(b) = body {
            msg["body"] = b;
        }
        let _ = write_message(&mut self.writer, &msg);
    }

    fn send_output(&mut self, category: &str, text: &str) {
        self.send_event("output", Some(json!({ "category": category, "output": text })));
    }
}

#[derive(Default)]
struct PanelInput {
    key_queue: VecDeque<i64>,
    held_keys: HashSet<i64>,
    touch: Option<Touch>,
    mouse_origin: Option<(i16, i16)>,
    mouse_state: MouseState,
    dialog_reply: Option<DialogResult>,
}

struct PanelSync<W: Write + Send + 'static> {
    writer: Mutex<DapWriter<W>>,
    input: Mutex<PanelInput>,
    wake: Condvar,
    interrupt: Arc<AtomicBool>,
    pause_requested: AtomicBool,
    breakpoints: Mutex<BTreeSet<usize>>,
}

impl<W: Write + Send + 'static> PanelSync<W> {
    fn emit_frame(&self, grob: &Grob) {
        if let Some(png) = grob_to_png_base64(grob) {
            if let Ok(mut w) = self.writer.lock() {
                w.send_event("ppl/frame", Some(json!({ "png": png })));
            }
        }
    }
}

struct PanelDapHost<W: Write + Send + 'static> {
    sync: Arc<PanelSync<W>>,
    start_time: Instant,
    last_frame_sent: Option<Instant>,
    last_screen: Grob,
    dirty: bool,
}

impl<W: Write + Send + 'static> PanelDapHost<W> {
    fn new(sync: Arc<PanelSync<W>>) -> Self {
        Self {
            sync,
            start_time: Instant::now(),
            last_frame_sent: None,
            last_screen: Grob::screen(),
            dirty: false,
        }
    }

    fn check_interrupted(&self) -> Result<(), RuntimeError> {
        if self.sync.interrupt.load(Ordering::Acquire) {
            Err(RuntimeError::new(ErrorKind::Interrupted, "stopped by debugger"))
        } else {
            Ok(())
        }
    }

    fn flush_frame(&mut self, force: bool) {
        if !force && !self.dirty {
            return;
        }
        let now = Instant::now();
        if !force
            && let Some(prev) = self.last_frame_sent
            && now.duration_since(prev) < Duration::from_millis(33)
        {
            return;
        }
        self.sync.emit_frame(&self.last_screen);
        self.last_frame_sent = Some(now);
        self.dirty = false;
    }
}

impl<W: Write + Send + 'static> Host for PanelDapHost<W> {
    fn print(&mut self, text: &str) {
        if let Ok(mut w) = self.sync.writer.lock() {
            w.send_output("stdout", &format!("{text}\n"));
        }
    }

    fn present(&mut self, screen: &Grob, terminal: Option<&[String]>) {
        if let Some(lines) = terminal {
            self.last_screen = render_terminal(lines);
        } else {
            self.last_screen = screen.clone();
        }
        self.dirty = true;
        self.flush_frame(false);
    }

    fn poll_key(&mut self) -> Result<Option<i64>, RuntimeError> {
        self.check_interrupted()?;
        self.flush_frame(false);
        let mut g = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        Ok(g.key_queue.pop_front())
    }

    fn is_key_down(&mut self, key: i64) -> Result<bool, RuntimeError> {
        self.check_interrupted()?;
        let g = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        Ok(g.held_keys.contains(&key))
    }

    fn wait_key(&mut self, timeout_s: Option<f64>) -> Result<Option<i64>, RuntimeError> {
        self.flush_frame(true);
        let deadline = timeout_s.map(|s| Instant::now() + Duration::from_secs_f64(s.max(0.0)));
        let mut g = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.sync.interrupt.load(Ordering::Acquire) {
                return Err(RuntimeError::new(ErrorKind::Interrupted, "stopped by debugger"));
            }
            if let Some(k) = g.key_queue.pop_front() {
                return Ok(Some(k));
            }
            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    return Ok(None);
                }
                let slice = (dl - now).min(Duration::from_millis(50));
                let (ng, _) = self.sync.wake.wait_timeout(g, slice).unwrap_or_else(|e| e.into_inner());
                g = ng;
            } else {
                let (ng, _) = self
                    .sync
                    .wake
                    .wait_timeout(g, Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner());
                g = ng;
            }
        }
    }

    fn sleep(&mut self, seconds: f64) -> Result<(), RuntimeError> {
        self.flush_frame(false);
        if seconds <= 0.0 {
            return self.check_interrupted();
        }
        let deadline = Instant::now() + Duration::from_secs_f64(seconds);
        let mut g = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        while Instant::now() < deadline {
            if self.sync.interrupt.load(Ordering::Acquire) {
                return Err(RuntimeError::new(ErrorKind::Interrupted, "stopped by debugger"));
            }
            let slice = (deadline - Instant::now()).min(Duration::from_millis(50));
            let (ng, _) = self.sync.wake.wait_timeout(g, slice).unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
        Ok(())
    }

    fn touch(&mut self) -> Result<Option<Touch>, RuntimeError> {
        self.check_interrupted()?;
        let g = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        Ok(g.touch)
    }

    fn mouse_state(&mut self) -> Result<MouseState, RuntimeError> {
        self.check_interrupted()?;
        let g = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        Ok(g.mouse_state)
    }

    fn dialog(&mut self, dialog: &Dialog, screen: &Grob) -> Result<DialogResult, RuntimeError> {
        self.last_screen = screen.clone();
        self.flush_frame(true);
        let body = match dialog {
            Dialog::Message { text } => json!({ "kind": "message", "text": text }),
            Dialog::MessageChoice { text, ok_cancel } => {
                json!({ "kind": "message_choice", "text": text, "ok_cancel": ok_cancel })
            }
            Dialog::Choose { title, items, current } => {
                json!({ "kind": "choose", "title": title, "items": items, "current": current })
            }
            Dialog::Input { title, fields, error, .. } => json!({
                "kind": "input",
                "title": title,
                "error": error,
                "fields": fields.iter().map(|f| json!({
                    "label": f.label, "help": f.help, "current": f.current
                })).collect::<Vec<_>>(),
            }),
            Dialog::List { title, items, .. } => {
                json!({ "kind": "choose", "title": title, "items": items, "current": 0 })
            }
            Dialog::Matrix(_) => {
                return Err(RuntimeError::new(
                    ErrorKind::Unsupported,
                    "EDITMAT dialog is not supported in the docked panel",
                ));
            }
        };
        {
            let mut g = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
            g.dialog_reply = None;
        }
        if let Ok(mut w) = self.sync.writer.lock() {
            w.send_event("ppl/dialog", Some(body));
        }
        let mut g = self.sync.input.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.sync.interrupt.load(Ordering::Acquire) {
                return Err(RuntimeError::new(ErrorKind::Interrupted, "stopped by debugger"));
            }
            if let Some(reply) = g.dialog_reply.take() {
                return Ok(reply);
            }
            let (ng, _) = self
                .sync
                .wake
                .wait_timeout(g, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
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
        (2026, 1, 1, (secs / 3600) % 24, (secs / 60) % 60, (secs % 60) as f64)
    }

    fn interrupt_flag(&self) -> Option<Arc<AtomicBool>> {
        Some(self.sync.interrupt.clone())
    }
}

struct PanelDapDebugger<W: Write + Send + 'static> {
    sync: Arc<PanelSync<W>>,
    pause_rx: mpsc::Receiver<Json>,
    source: SourceFile,
    program_path: String,
    mode: StepMode,
    first_stop_is_entry: bool,
    prev_stmt: Option<(String, usize, usize)>,
}

impl<W: Write + Send + 'static> Debugger for PanelDapDebugger<W> {
    fn on_statement(
        &mut self,
        machine: &Machine,
        function: &str,
        span: Span,
        depth: usize,
    ) -> DebugAction {
        if self.sync.interrupt.load(Ordering::Acquire) {
            return DebugAction::Abort;
        }

        let lc = self.source.line_col(span.start);
        let (line, col) = (lc.line as usize, lc.col as usize);
        let location = (function.to_owned(), line, depth);
        let prev = self.prev_stmt.replace(location.clone());
        let at_breakpoint = self
            .sync
            .breakpoints
            .lock()
            .map(|bps| bps.contains(&line))
            .unwrap_or(false)
            && prev != Some(location);
        let pause_req = self.sync.pause_requested.swap(false, Ordering::AcqRel);

        if !at_breakpoint && !pause_req && !should_stop(self.mode, depth) {
            return DebugAction::Continue;
        }

        // Push the exact current framebuffer so the docked panel updates on every step!
        if let Some(g0) = machine.grob(0) {
            self.sync.emit_frame(g0);
        } else if !machine.terminal.is_empty() {
            self.sync.emit_frame(&render_terminal(&machine.terminal));
        }

        let reason = if self.first_stop_is_entry {
            self.first_stop_is_entry = false;
            "entry"
        } else if pause_req {
            "pause"
        } else if at_breakpoint {
            "breakpoint"
        } else {
            "step"
        };

        if let Ok(mut w) = self.sync.writer.lock() {
            w.send_event(
                "stopped",
                Some(json!({
                    "reason": reason,
                    "threadId": 1,
                    "allThreadsStopped": true
                })),
            );
        }

        let fmt = machine.settings.format();

        loop {
            let Ok(req) = self.pause_rx.recv() else {
                return DebugAction::Abort;
            };
            if self.sync.interrupt.load(Ordering::Acquire) {
                return DebugAction::Abort;
            }
            let cmd = req.get("command").and_then(Json::as_str).unwrap_or("");
            match cmd {
                "threads" => {
                    if let Ok(mut w) = self.sync.writer.lock() {
                        w.send_response(
                            &req,
                            true,
                            Some(json!({ "threads": [{ "id": 1, "name": "HP Prime VM" }] })),
                            None,
                        );
                    }
                }
                "stackTrace" => {
                    let frames = machine.call_stack();
                    let mut dap_frames = Vec::new();
                    for (i, (fname, fspan)) in frames.iter().enumerate() {
                        let (fl, fc) = if i == 0 {
                            (line, col)
                        } else {
                            let flc = self.source.line_col(fspan.start);
                            (flc.line as usize, flc.col as usize)
                        };
                        dap_frames.push(json!({
                            "id": i,
                            "name": format!("{fname}()"),
                            "source": { "name": self.source.name, "path": self.program_path },
                            "line": fl,
                            "column": fc
                        }));
                    }
                    let total = dap_frames.len();
                    if let Ok(mut w) = self.sync.writer.lock() {
                        w.send_response(
                            &req,
                            true,
                            Some(json!({ "stackFrames": dap_frames, "totalFrames": total })),
                            None,
                        );
                    }
                }
                "scopes" => {
                    let frame_id = req
                        .get("arguments")
                        .and_then(|a| a.get("frameId"))
                        .and_then(Json::as_u64)
                        .unwrap_or(0);
                    if let Ok(mut w) = self.sync.writer.lock() {
                        w.send_response(
                            &req,
                            true,
                            Some(json!({
                                "scopes": [
                                    { "name": "Locals", "variablesReference": frame_id * 2 + 1, "expensive": false },
                                    { "name": "Globals", "variablesReference": frame_id * 2 + 2, "expensive": false }
                                ]
                            })),
                            None,
                        );
                    }
                }
                "variables" => {
                    let vref = req
                        .get("arguments")
                        .and_then(|a| a.get("variablesReference"))
                        .and_then(Json::as_u64)
                        .unwrap_or(0);
                    let mut vars_json = Vec::new();
                    if vref > 0 {
                        let frame_idx = ((vref - 1) / 2) as usize;
                        let is_locals = (vref - 1).is_multiple_of(2);
                        let list = if is_locals {
                            machine.locals(frame_idx)
                        } else {
                            machine.globals_for_frame(frame_idx)
                        };
                        for (name, val) in list {
                            vars_json.push(json!({
                                "name": name,
                                "value": val.display(fmt),
                                "variablesReference": 0
                            }));
                        }
                    }
                    if let Ok(mut w) = self.sync.writer.lock() {
                        w.send_response(&req, true, Some(json!({ "variables": vars_json })), None);
                    }
                }
                "evaluate" => {
                    let expr = req
                        .get("arguments")
                        .and_then(|a| a.get("expression"))
                        .and_then(Json::as_str)
                        .unwrap_or("")
                        .trim();
                    let frame_idx = req
                        .get("arguments")
                        .and_then(|a| a.get("frameId"))
                        .and_then(Json::as_u64)
                        .unwrap_or(0) as usize;
                    if let Ok(mut w) = self.sync.writer.lock() {
                        if let Some((_, val)) = find_var(machine.locals(frame_idx), expr)
                            .or_else(|| find_var(machine.globals_for_frame(frame_idx), expr))
                        {
                            w.send_response(
                                &req,
                                true,
                                Some(json!({ "result": val.display(fmt), "variablesReference": 0 })),
                                None,
                            );
                        } else {
                            w.send_response(
                                &req,
                                false,
                                None,
                                Some(&format!("Variable `{expr}` not found in frame #{frame_idx}")),
                            );
                        }
                    }
                }
                "continue" => {
                    self.mode = StepMode::Continue;
                    if let Ok(mut w) = self.sync.writer.lock() {
                        w.send_response(&req, true, Some(json!({ "allThreadsContinued": true })), None);
                    }
                    return DebugAction::Continue;
                }
                "next" => {
                    self.mode = StepMode::Next(depth);
                    if let Ok(mut w) = self.sync.writer.lock() {
                        w.send_response(&req, true, None, None);
                    }
                    return DebugAction::Continue;
                }
                "stepIn" => {
                    self.mode = StepMode::StepIn;
                    if let Ok(mut w) = self.sync.writer.lock() {
                        w.send_response(&req, true, None, None);
                    }
                    return DebugAction::Continue;
                }
                "stepOut" => {
                    self.mode = StepMode::StepOut(depth);
                    if let Ok(mut w) = self.sync.writer.lock() {
                        w.send_response(&req, true, None, None);
                    }
                    return DebugAction::Continue;
                }
                "disconnect" | "terminate" => {
                    return DebugAction::Abort;
                }
                _ => {
                    if let Ok(mut w) = self.sync.writer.lock() {
                        w.send_response(&req, true, None, None);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_panel_dap<R: BufRead + Send + 'static, W: Write + Send + 'static>(
    transport: Rc<std::cell::RefCell<DapTransport<R, W>>>,
    cfg: LaunchConfig,
    file: SourceFile,
    prog: ppl_compiler::CompiledProgram,
    entry: String,
    parsed_args: Vec<Value>,
    program_path: String,
    breakpoints: BTreeSet<usize>,
    settings: Settings,
) -> u8 {
    let Ok(cell) = Rc::try_unwrap(transport) else {
        return exit::IO;
    };
    let tr = cell.into_inner();
    let mut reader = tr.reader;

    let sync = Arc::new(PanelSync {
        writer: Mutex::new(DapWriter {
            writer: tr.writer,
            seq: tr.seq,
        }),
        input: Mutex::new(PanelInput::default()),
        wake: Condvar::new(),
        interrupt: Arc::new(AtomicBool::new(false)),
        pause_requested: AtomicBool::new(false),
        breakpoints: Mutex::new(breakpoints),
    });

    let (pause_tx, pause_rx) = mpsc::channel::<Json>();
    let sync_reader = sync.clone();
    let norm_program = normalize_path(&program_path);

    let reader_handle = std::thread::spawn(move || {
        while let Ok(Some(req)) = read_message(&mut reader) {
            let cmd = req.get("command").and_then(Json::as_str).unwrap_or("");
            match cmd {
                "ppl/key" => {
                    let args = req.get("arguments");
                    if let Some(code) = args.and_then(|a| a.get("code")).and_then(Json::as_i64) {
                        let down = args
                            .and_then(|a| a.get("down"))
                            .and_then(Json::as_bool)
                            .unwrap_or(true);
                        let mut g = sync_reader.input.lock().unwrap_or_else(|e| e.into_inner());
                        if down {
                            g.held_keys.insert(code);
                            g.key_queue.push_back(code);
                        } else {
                            g.held_keys.remove(&code);
                        }
                        sync_reader.wake.notify_all();
                    }
                    if let Ok(mut w) = sync_reader.writer.lock() {
                        w.send_response(&req, true, None, None);
                    }
                }
                "ppl/touch" => {
                    let args = req.get("arguments");
                    let down = args
                        .and_then(|a| a.get("down"))
                        .and_then(Json::as_bool)
                        .unwrap_or(false);
                    let x = args
                        .and_then(|a| a.get("x"))
                        .and_then(Json::as_i64)
                        .unwrap_or(0)
                        .clamp(0, 319);
                    let y = args
                        .and_then(|a| a.get("y"))
                        .and_then(Json::as_i64)
                        .unwrap_or(0)
                        .clamp(0, 239);
                    let mut g = sync_reader.input.lock().unwrap_or_else(|e| e.into_inner());
                    if down {
                        g.touch = Some(Touch { x, y });
                        let (ox, oy, kind) = match g.mouse_origin {
                            Some((ox, oy)) => (ox, oy, MouseKind::Drag),
                            None => {
                                g.mouse_origin = Some((x as i16, y as i16));
                                (x as i16, y as i16, MouseKind::New)
                            }
                        };
                        g.mouse_state = MouseState {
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
                        g.touch = None;
                        g.mouse_origin = None;
                        g.mouse_state = MouseState::default();
                    }
                    sync_reader.wake.notify_all();
                    if let Ok(mut w) = sync_reader.writer.lock() {
                        w.send_response(&req, true, None, None);
                    }
                }
                "ppl/dialogReply" => {
                    let args = req.get("arguments");
                    let cancelled = args
                        .and_then(|a| a.get("cancelled"))
                        .and_then(Json::as_bool)
                        .unwrap_or(false);
                    let reply = if cancelled {
                        DialogResult::Cancelled
                    } else if let Some(choice) =
                        args.and_then(|a| a.get("choice")).and_then(Json::as_u64)
                    {
                        DialogResult::Chosen(choice as usize)
                    } else if let Some(vals) =
                        args.and_then(|a| a.get("values")).and_then(Json::as_array)
                    {
                        DialogResult::Entered(
                            vals.iter()
                                .map(|v| v.as_str().unwrap_or("").to_owned())
                                .collect(),
                        )
                    } else {
                        DialogResult::Ok
                    };
                    let mut g = sync_reader.input.lock().unwrap_or_else(|e| e.into_inner());
                    g.dialog_reply = Some(reply);
                    sync_reader.wake.notify_all();
                    if let Ok(mut w) = sync_reader.writer.lock() {
                        w.send_response(&req, true, None, None);
                    }
                }
                "setBreakpoints" => {
                    let req_path = req_source_path(&req);
                    let matches_program = req_path.as_deref().is_none_or(|p| p == norm_program);
                    let mut verified = Vec::new();
                    let mut new_set = BTreeSet::new();
                    if let Some(bps) = req
                        .get("arguments")
                        .and_then(|a| a.get("breakpoints"))
                        .and_then(Json::as_array)
                    {
                        for bp in bps {
                            if let Some(line) = bp.get("line").and_then(Json::as_u64) {
                                let line = line as usize;
                                if line > 0 {
                                    new_set.insert(line);
                                    verified.push(json!({ "verified": matches_program, "line": line }));
                                }
                            }
                        }
                    }
                    if matches_program
                        && let Ok(mut bps) = sync_reader.breakpoints.lock()
                    {
                        *bps = new_set;
                    }
                    if let Ok(mut w) = sync_reader.writer.lock() {
                        w.send_response(&req, true, Some(json!({ "breakpoints": verified })), None);
                    }
                }
                "pause" => {
                    sync_reader.pause_requested.store(true, Ordering::Release);
                    if let Ok(mut w) = sync_reader.writer.lock() {
                        w.send_response(&req, true, None, None);
                    }
                }
                "disconnect" | "terminate" => {
                    sync_reader.interrupt.store(true, Ordering::Release);
                    sync_reader.wake.notify_all();
                    if let Ok(mut w) = sync_reader.writer.lock() {
                        w.send_response(&req, true, None, None);
                    }
                    let _ = pause_tx.send(req);
                    break;
                }
                _ => {
                    let _ = pause_tx.send(req);
                }
            }
        }
        sync_reader.interrupt.store(true, Ordering::Release);
        sync_reader.wake.notify_all();
    });

    let host = PanelDapHost::new(sync.clone());
    let debugger = Box::new(PanelDapDebugger {
        sync: sync.clone(),
        pause_rx,
        source: file,
        program_path,
        mode: if cfg.stop_on_entry {
            StepMode::StepIn
        } else {
            StepMode::Continue
        },
        first_stop_is_entry: cfg.stop_on_entry,
        prev_stmt: None,
    });

    let limits = Limits {
        max_time: None,
        max_steps: None,
        ..Limits::default()
    };
    let mut machine = Machine::new(Rc::new(prog), Box::new(host), settings, limits);
    machine.set_debugger(Some(debugger));

    let result = machine.call_function(&entry, parsed_args);

    // Flush final frame.
    if let Some(g0) = machine.grob(0) {
        sync.emit_frame(g0);
    } else if !machine.terminal.is_empty() {
        sync.emit_frame(&render_terminal(&machine.terminal));
    }

    let exit_code = match result {
        Ok(val) => {
            if let Ok(mut w) = sync.writer.lock() {
                w.send_output(
                    "console",
                    &format!(
                        "Program `{entry}` exited normally with value: {}\n",
                        val.display(machine.settings.format())
                    ),
                );
            }
            0
        }
        Err(e) if e.kind == ErrorKind::Interrupted => 0,
        Err(e) => {
            if let Ok(mut w) = sync.writer.lock() {
                w.send_output("stderr", &format!("Runtime error: {e}\n"));
            }
            1
        }
    };

    if let Ok(mut w) = sync.writer.lock() {
        w.send_event("exited", Some(json!({ "exitCode": exit_code })));
        w.send_event("terminated", None);
    }

    let _ = reader_handle.join();
    exit::OK
}

fn run_gui_dap<R: BufRead + Send + 'static, W: Write + Send + 'static>(
    transport: Rc<std::cell::RefCell<DapTransport<R, W>>>,
    cfg: LaunchConfig,
    file: SourceFile,
    prog: ppl_compiler::CompiledProgram,
    entry: String,
    program_path: String,
    breakpoints: BTreeSet<usize>,
    settings: Settings,
) -> u8 {
    let Ok(cell) = Rc::try_unwrap(transport) else {
        return exit::IO;
    };
    let tr = cell.into_inner();
    let seq = tr.seq;
    let mut reader = tr.reader;
    let writer = tr.writer;

    let bridge = VmBridge::new();
    bridge.set_source(file.clone());
    bridge.set_breakpoints(&breakpoints);
    bridge.stop_at_entry.store(cfg.stop_on_entry, Ordering::Release);

    enum GuiDapMsg {
        DapRequest(Json),
        DapEof,
        VmPaused,
        SessionDone(Option<WorkerOutcome>),
    }

    let (tx, rx) = mpsc::channel::<GuiDapMsg>();

    // Wake coordinator whenever the VM pauses at a breakpoint or step.
    let tx_pause = tx.clone();
    bridge.set_wake_ui(move || {
        let _ = tx_pause.send(GuiDapMsg::VmPaused);
    });

    // Reader thread: reads DAP requests from stdin while GUI owns main thread.
    let tx_req = tx.clone();
    std::thread::spawn(move || {
        loop {
            match read_message(&mut reader) {
                Ok(Some(msg)) => {
                    if tx_req.send(GuiDapMsg::DapRequest(msg)).is_err() {
                        break;
                    }
                }
                _ => {
                    let _ = tx_req.send(GuiDapMsg::DapEof);
                    break;
                }
            }
        }
    });

    // Coordinator thread: serves DAP requests against VmBridge + current pause snapshot.
    let bridge_coord = bridge.clone();
    let source_name = file.name.clone();
    let entry_name = entry.clone();
    let coord_handle = std::thread::spawn(move || {
        let mut out = DapTransport {
            reader: io::empty(),
            writer,
            seq,
        };
        let mut current_snapshot: Option<DebugPauseSnapshot> = None;
        let mut first_stop_is_entry = cfg.stop_on_entry;
        let mut active_bps = breakpoints;

        while let Ok(ev) = rx.recv() {
            match ev {
                GuiDapMsg::VmPaused => {
                    if let Some(snap) = bridge_coord.take_pause_snapshot() {
                        let reason = if first_stop_is_entry {
                            first_stop_is_entry = false;
                            "entry"
                        } else if active_bps.contains(&snap.line) {
                            "breakpoint"
                        } else {
                            "step"
                        };
                        current_snapshot = Some(snap);
                        out.send_event(
                            "stopped",
                            Some(json!({
                                "reason": reason,
                                "threadId": 1,
                                "allThreadsStopped": true
                            })),
                        );
                    }
                }
                GuiDapMsg::DapRequest(req) => {
                    let cmd = req.get("command").and_then(Json::as_str).unwrap_or("");
                    match cmd {
                        "threads" => {
                            out.send_response(
                                &req,
                                true,
                                Some(json!({ "threads": [{ "id": 1, "name": "HP Prime VM" }] })),
                                None,
                            );
                        }
                        "stackTrace" => {
                            let mut dap_frames = Vec::new();
                            if let Some(snap) = &current_snapshot {
                                for (i, f) in snap.frames.iter().enumerate() {
                                    dap_frames.push(json!({
                                        "id": i,
                                        "name": format!("{}()", f.function),
                                        "source": {
                                            "name": source_name,
                                            "path": program_path
                                        },
                                        "line": f.line,
                                        "column": f.col
                                    }));
                                }
                            }
                            let total = dap_frames.len();
                            out.send_response(
                                &req,
                                true,
                                Some(json!({ "stackFrames": dap_frames, "totalFrames": total })),
                                None,
                            );
                        }
                        "scopes" => {
                            let frame_id = req
                                .get("arguments")
                                .and_then(|a| a.get("frameId"))
                                .and_then(Json::as_u64)
                                .unwrap_or(0);
                            out.send_response(
                                &req,
                                true,
                                Some(json!({
                                    "scopes": [
                                        { "name": "Locals", "variablesReference": frame_id * 2 + 1, "expensive": false },
                                        { "name": "Globals", "variablesReference": frame_id * 2 + 2, "expensive": false }
                                    ]
                                })),
                                None,
                            );
                        }
                        "variables" => {
                            let vref = req
                                .get("arguments")
                                .and_then(|a| a.get("variablesReference"))
                                .and_then(Json::as_u64)
                                .unwrap_or(0);
                            let mut vars_json = Vec::new();
                            if vref > 0
                                && let Some(snap) = &current_snapshot
                            {
                                let frame_idx = ((vref - 1) / 2) as usize;
                                let is_locals = (vref - 1).is_multiple_of(2);
                                if let Some(frame) = snap.frames.get(frame_idx) {
                                    let list = if is_locals {
                                        &frame.locals
                                    } else {
                                        &frame.globals
                                    };
                                    for v in list {
                                        vars_json.push(json!({
                                            "name": v.name,
                                            "value": v.preview,
                                            "type": v.type_name,
                                            "variablesReference": 0
                                        }));
                                    }
                                }
                            }
                            out.send_response(&req, true, Some(json!({ "variables": vars_json })), None);
                        }
                        "evaluate" => {
                            let expr = req
                                .get("arguments")
                                .and_then(|a| a.get("expression"))
                                .and_then(Json::as_str)
                                .unwrap_or("")
                                .trim();
                            let frame_idx = req
                                .get("arguments")
                                .and_then(|a| a.get("frameId"))
                                .and_then(Json::as_u64)
                                .unwrap_or(0) as usize;
                            let found = current_snapshot
                                .as_ref()
                                .and_then(|snap| snap.frames.get(frame_idx))
                                .and_then(|f| {
                                    f.locals
                                        .iter()
                                        .chain(f.globals.iter())
                                        .find(|v| v.name.eq_ignore_ascii_case(expr))
                                });
                            if let Some(v) = found {
                                out.send_response(
                                    &req,
                                    true,
                                    Some(json!({
                                        "result": v.preview,
                                        "type": v.type_name,
                                        "variablesReference": 0
                                    })),
                                    None,
                                );
                            } else {
                                out.send_response(
                                    &req,
                                    false,
                                    None,
                                    Some(&format!("Variable `{expr}` not found in frame #{frame_idx}")),
                                );
                            }
                        }
                        "setBreakpoints" => {
                            let req_path = req_source_path(&req);
                            let matches_program = req_path
                                .as_deref()
                                .is_none_or(|p| p == normalize_path(&program_path));
                            if matches_program {
                                active_bps.clear();
                            }
                            let mut verified = Vec::new();
                            if let Some(bps) = req
                                .get("arguments")
                                .and_then(|a| a.get("breakpoints"))
                                .and_then(Json::as_array)
                            {
                                for bp in bps {
                                    if let Some(line) = bp.get("line").and_then(Json::as_u64) {
                                        let line = line as usize;
                                        if line > 0 {
                                            if matches_program {
                                                active_bps.insert(line);
                                            }
                                            verified.push(json!({ "verified": matches_program, "line": line }));
                                        }
                                    }
                                }
                            }
                            if matches_program {
                                bridge_coord.set_breakpoints(&active_bps);
                            }
                            out.send_response(&req, true, Some(json!({ "breakpoints": verified })), None);
                        }
                        "continue" => {
                            current_snapshot = None;
                            bridge_coord.post_command(DebugCommand::Continue);
                            out.send_response(&req, true, Some(json!({ "allThreadsContinued": true })), None);
                        }
                        "next" => {
                            current_snapshot = None;
                            bridge_coord.post_command(DebugCommand::StepOver);
                            out.send_response(&req, true, None, None);
                        }
                        "stepIn" => {
                            current_snapshot = None;
                            bridge_coord.post_command(DebugCommand::StepInto);
                            out.send_response(&req, true, None, None);
                        }
                        "stepOut" => {
                            current_snapshot = None;
                            bridge_coord.post_command(DebugCommand::StepOut);
                            out.send_response(&req, true, None, None);
                        }
                        "disconnect" | "terminate" => {
                            bridge_coord.post_command(DebugCommand::Stop);
                            out.send_response(&req, true, None, None);
                            break;
                        }
                        _ => {
                            out.send_response(&req, true, None, None);
                        }
                    }
                }
                GuiDapMsg::DapEof => {
                    bridge_coord.post_command(DebugCommand::Stop);
                    break;
                }
                GuiDapMsg::SessionDone(outcome) => {
                    let exit_code = match outcome {
                        Some(WorkerOutcome::Success { value_str, .. }) => {
                            out.send_output(
                                "console",
                                &format!("Program `{entry_name}` exited normally with value: {value_str}\n"),
                            );
                            0
                        }
                        Some(WorkerOutcome::Error(e)) => {
                            out.send_output("stderr", &format!("Runtime error: {e}\n"));
                            1
                        }
                        None => 0,
                    };
                    out.send_event("exited", Some(json!({ "exitCode": exit_code })));
                    out.send_event("terminated", None);
                    // Wait briefly for final disconnect request.
                    while let Ok(GuiDapMsg::DapRequest(req)) = rx.recv() {
                        let cmd = req.get("command").and_then(Json::as_str).unwrap_or("");
                        out.send_response(&req, true, None, None);
                        if cmd == "disconnect" || cmd == "terminate" {
                            break;
                        }
                    }
                    break;
                }
            }
        }
    });

    let worker_config = WorkerConfig {
        prog,
        catalog: None,
        entry: Some(entry),
        args: cfg.args,
        settings,
        limits: Limits {
            max_time: None,
            ..Limits::default()
        },
        seed: 0x5EED,
        echo: false,
        debug: Some(bridge),
    };

    let app_config = GuiAppConfig {
        title: format!("HP Prime Debug — {}", file.name),
        width: 640,
        height: 480,
        integer_scaling: true,
        bg_color: 0x0010_1014,
        exit_on_finish: true,
        exit_after: None,
        key_script: None,
    };

    let outcome = run_gui_session(app_config, Some(worker_config))
        .ok()
        .and_then(|s| s.outcome);
    let _ = tx.send(GuiDapMsg::SessionDone(outcome));
    let _ = coord_handle.join();
    exit::OK
}

fn run_session<R: BufRead + Send + 'static, W: Write + Send + 'static>(reader: R, writer: W) -> u8 {
    let transport = Rc::new(std::cell::RefCell::new(DapTransport::new(reader, writer)));
    let mut launch: Option<LaunchConfig> = None;
    let mut breakpoints_by_path: HashMap<String, BTreeSet<usize>> = HashMap::new();
    let mut fallback_breakpoints: BTreeSet<usize> = BTreeSet::new();

    // Configuration phase: initialize -> launch -> setBreakpoints -> configurationDone
    loop {
        let next_msg = { transport.borrow_mut().read() };
        let Ok(Some(req)) = next_msg else {
            return exit::OK;
        };
        let cmd = req.get("command").and_then(Json::as_str).unwrap_or("");
        match cmd {
            "initialize" => {
                let mut tr = transport.borrow_mut();
                tr.send_response(
                    &req,
                    true,
                    Some(json!({
                        "supportsConfigurationDoneRequest": true,
                        "supportsEvaluateForHovers": true,
                        "supportsTerminateRequest": true,
                    })),
                    None,
                );
                tr.send_event("initialized", None);
            }
            "launch" => match parse_launch_config(&req) {
                Ok(cfg) => {
                    launch = Some(cfg);
                    transport.borrow_mut().send_response(&req, true, None, None);
                }
                Err(msg) => {
                    transport
                        .borrow_mut()
                        .send_response(&req, false, None, Some(&msg));
                    return exit::USAGE;
                }
            },
            "setBreakpoints" => {
                let mut set = BTreeSet::new();
                let mut verified = Vec::new();
                if let Some(bps) = req
                    .get("arguments")
                    .and_then(|a| a.get("breakpoints"))
                    .and_then(Json::as_array)
                {
                    for bp in bps {
                        if let Some(line) = bp.get("line").and_then(Json::as_u64) {
                            let line = line as usize;
                            if line > 0 {
                                set.insert(line);
                                verified.push(json!({ "verified": true, "line": line }));
                            }
                        }
                    }
                }
                if let Some(src_path) = req_source_path(&req) {
                    breakpoints_by_path.insert(src_path, set);
                } else {
                    fallback_breakpoints = set;
                }
                transport.borrow_mut().send_response(
                    &req,
                    true,
                    Some(json!({ "breakpoints": verified })),
                    None,
                );
            }
            "configurationDone" => {
                transport.borrow_mut().send_response(&req, true, None, None);
                break;
            }
            "disconnect" | "terminate" => {
                transport.borrow_mut().send_response(&req, true, None, None);
                return exit::OK;
            }
            _ => {
                transport.borrow_mut().send_response(&req, true, None, None);
            }
        }
    }

    let Some(cfg) = launch else {
        transport
            .borrow_mut()
            .send_output("stderr", "No launch configuration received.\n");
        transport.borrow_mut().send_event("terminated", None);
        return exit::USAGE;
    };

    let program_path = cfg.program.to_string_lossy().into_owned();
    let breakpoints = breakpoints_by_path
        .remove(&normalize_path(&program_path))
        .unwrap_or(fallback_breakpoints);
    let file = match common::load_source(Some(&cfg.program), None) {
        Ok(f) => f,
        Err(e) => {
            let mut tr = transport.borrow_mut();
            tr.send_output("stderr", &format!("Failed to load source: {e}\n"));
            tr.send_event("terminated", None);
            return exit::IO;
        }
    };

    let (prog_opt, diags) = compile_source(&file, &CompileOptions::default());
    let Some(prog) = prog_opt else {
        let mut tr = transport.borrow_mut();
        for d in diags.items.iter() {
            let lc = file.line_col(d.span.start);
            tr.send_output(
                "stderr",
                &format!("{}:{}:{}: {}\n", file.name, lc.line, lc.col, d.message),
            );
        }
        tr.send_event("exited", Some(json!({ "exitCode": 1 })));
        tr.send_event("terminated", None);
        return exit::COMPILE;
    };

    let stem = cfg.program.file_stem().and_then(|s| s.to_str());
    let entry = match common::pick_entry(&prog, cfg.entry.as_deref(), stem) {
        Ok(e) => e,
        Err(e) => {
            let mut tr = transport.borrow_mut();
            tr.send_output("stderr", &format!("{e}\n"));
            tr.send_event("exited", Some(json!({ "exitCode": 2 })));
            tr.send_event("terminated", None);
            return exit::USAGE;
        }
    };

    let settings = Settings {
        angle: cfg.angle,
        ..Settings::default()
    };
    let parsed_args = match common::parse_args(cfg.args.as_deref(), &settings) {
        Ok(a) => a,
        Err(e) => {
            let mut tr = transport.borrow_mut();
            tr.send_output("stderr", &format!("{e}\n"));
            tr.send_event("exited", Some(json!({ "exitCode": 2 })));
            tr.send_event("terminated", None);
            return exit::USAGE;
        }
    };

    if cfg.gui {
        return run_gui_dap(
            transport,
            cfg,
            file,
            prog,
            entry,
            program_path,
            breakpoints,
            settings,
        );
    }
    if cfg.panel {
        return run_panel_dap(
            transport,
            cfg,
            file,
            prog,
            entry,
            parsed_args,
            program_path,
            breakpoints,
            settings,
        );
    }

    let mut host = HeadlessHost::new();
    if let Some(ks) = &cfg.keys {
        match parse_key_script(ks) {
            Ok(script) => {
                host.keys = script.into();
            }
            Err(e) => {
                let mut tr = transport.borrow_mut();
                tr.send_output("stderr", &format!("Invalid keys script: {e}\n"));
                tr.send_event("exited", Some(json!({ "exitCode": 2 })));
                tr.send_event("terminated", None);
                return exit::USAGE;
            }
        }
    }
    host.inputs = cfg
        .inputs
        .iter()
        .map(|t| ppl_vm::ScriptedInput::parse(t))
        .collect();
    host.choices = cfg.choices.into();

    let aborted = Rc::new(Cell::new(false));
    let debugger = Box::new(DapDebugger {
        transport: transport.clone(),
        source: file.clone(),
        program_path,
        breakpoints,
        mode: if cfg.stop_on_entry {
            StepMode::StepIn
        } else {
            StepMode::Continue
        },
        first_stop_is_entry: cfg.stop_on_entry,
        prev_stmt: None,
        emitted_terminal_lines: 0,
        aborted: aborted.clone(),
    });

    let limits = Limits {
        max_time: None,
        ..Limits::default()
    };
    let mut machine = Machine::new(Rc::new(prog), Box::new(host), settings, limits);
    machine.set_debugger(Some(debugger));

    let result = machine.call_function(&entry, parsed_args);

    let exit_code = match result {
        Ok(val) => {
            let mut tr = transport.borrow_mut();
            tr.send_output(
                "console",
                &format!(
                    "Program `{entry}` exited normally with value: {}\n",
                    val.display(machine.settings.format())
                ),
            );
            0
        }
        Err(_) if aborted.get() => 0,
        Err(e) => {
            let mut tr = transport.borrow_mut();
            tr.send_output("stderr", &format!("Runtime error: {e}\n"));
            1
        }
    };

    {
        let mut tr = transport.borrow_mut();
        tr.send_event("exited", Some(json!({ "exitCode": exit_code })));
        tr.send_event("terminated", None);
    }

    // Drain final disconnect request cleanly if client sends one.
    while let Ok(Some(req)) = { transport.borrow_mut().read() } {
        let cmd = req.get("command").and_then(Json::as_str).unwrap_or("");
        transport.borrow_mut().send_response(&req, true, None, None);
        if cmd == "disconnect" || cmd == "terminate" {
            break;
        }
    }

    exit::OK
}

pub fn run(_opts: DapOpts) -> u8 {
    run_session(BufReader::new(io::stdin()), BufWriter::new(io::stdout()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    fn frame(v: Json) -> Vec<u8> {
        let mut buf = Vec::new();
        write_message(&mut buf, &v).unwrap();
        buf
    }

    #[test]
    fn dap_runs_stops_at_breakpoint_and_inspects_locals() {
        let dir = tempfile::tempdir().unwrap();
        let prog_path = dir.path().join("demo.ppl");
        std::fs::write(
            &prog_path,
            "EXPORT DEMO()\nBEGIN\n  LOCAL x := 41;\n  x := x + 1;\n  RETURN x;\nEND;\n",
        )
        .unwrap();

        let mut input = Vec::new();
        input.extend(frame(json!({"seq":1,"type":"request","command":"initialize","arguments":{}})));
        input.extend(frame(json!({"seq":2,"type":"request","command":"launch","arguments":{"program": prog_path.to_string_lossy()}})));
        input.extend(frame(json!({"seq":3,"type":"request","command":"setBreakpoints","arguments":{"breakpoints":[{"line":4}]}})));
        input.extend(frame(json!({"seq":4,"type":"request","command":"configurationDone"})));
        // When stopped at line 4, inspect stackTrace, scopes, locals, evaluate x, then continue
        input.extend(frame(json!({"seq":5,"type":"request","command":"stackTrace","arguments":{"threadId":1}})));
        input.extend(frame(json!({"seq":6,"type":"request","command":"variables","arguments":{"variablesReference":1}})));
        input.extend(frame(json!({"seq":7,"type":"request","command":"evaluate","arguments":{"expression":"x","frameId":0}})));
        input.extend(frame(json!({"seq":8,"type":"request","command":"continue","arguments":{"threadId":1}})));
        input.extend(frame(json!({"seq":9,"type":"request","command":"disconnect"})));

        let out_shared = Arc::new(Mutex::new(Vec::<u8>::new()));

        struct SharedWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let code = run_session(Cursor::new(input), SharedWriter(out_shared.clone()));
        assert_eq!(code, exit::OK);

        let raw = out_shared.lock().unwrap().clone();
        let mut cursor = Cursor::new(raw);
        let mut messages = Vec::new();
        while let Ok(Some(m)) = read_message(&mut cursor) {
            messages.push(m);
        }

        assert!(messages.iter().any(|m| m["event"] == "stopped" && m["body"]["reason"] == "breakpoint"));
        assert!(messages.iter().any(|m| {
            m["command"] == "evaluate" && m["success"] == true && m["body"]["result"] == "41"
        }));
        assert!(messages.iter().any(|m| m["event"] == "terminated"));
    }

    #[test]
    fn dap_panel_mode_hits_breakpoint_and_emits_frame() {
        let dir = tempfile::tempdir().unwrap();
        let prog_path = dir.path().join("panel_demo.ppl");
        std::fs::write(
            &prog_path,
            "EXPORT PANEL_DEMO()\nBEGIN\n  LOCAL x := 10;\n  RECT_P(0, 0, 100, 100, 0, 255);\n  x := x + 5;\n  RETURN x;\nEND;\n",
        )
        .unwrap();

        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        let (out_tx, out_rx) = mpsc::channel::<Json>();

        struct ChanReader {
            rx: mpsc::Receiver<Vec<u8>>,
            buf: Vec<u8>,
            pos: usize,
        }
        impl io::Read for ChanReader {
            fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                while self.pos >= self.buf.len() {
                    match self.rx.recv() {
                        Ok(chunk) => {
                            self.buf = chunk;
                            self.pos = 0;
                        }
                        Err(_) => return Ok(0),
                    }
                }
                let n = (self.buf.len() - self.pos).min(dst.len());
                dst[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        struct ChanWriter {
            tx: mpsc::Sender<Json>,
            buf: Vec<u8>,
        }
        impl Write for ChanWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.buf.extend_from_slice(data);
                loop {
                    let mut cur = Cursor::new(&self.buf);
                    if let Ok(Some(msg)) = read_message(&mut cur) {
                        let consumed = cur.position() as usize;
                        self.buf.drain(..consumed);
                        let _ = self.tx.send(msg);
                    } else {
                        break;
                    }
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let session_thread = std::thread::spawn(move || {
            let reader = BufReader::new(ChanReader {
                rx: in_rx,
                buf: Vec::new(),
                pos: 0,
            });
            let writer = ChanWriter {
                tx: out_tx,
                buf: Vec::new(),
            };
            run_session(reader, writer)
        });

        in_tx.send(frame(json!({"seq":1,"type":"request","command":"initialize","arguments":{}}))).unwrap();
        in_tx.send(frame(json!({"seq":2,"type":"request","command":"launch","arguments":{"program": prog_path.to_string_lossy(), "panel": true}}))).unwrap();
        in_tx.send(frame(json!({"seq":3,"type":"request","command":"setBreakpoints","arguments":{"source":{"path": prog_path.to_string_lossy()},"breakpoints":[{"line":5}]}}))).unwrap();
        in_tx.send(frame(json!({"seq":4,"type":"request","command":"configurationDone"}))).unwrap();

        let mut saw_frame = false;
        let mut saw_stopped = false;
        let mut saw_eval = false;
        let mut saw_terminated = false;

        while let Ok(msg) = out_rx.recv_timeout(Duration::from_secs(5)) {
            if msg["event"] == "ppl/frame" {
                saw_frame = true;
            }
            if msg["event"] == "stopped" && msg["body"]["reason"] == "breakpoint" {
                saw_stopped = true;
                in_tx.send(frame(json!({"seq":5,"type":"request","command":"evaluate","arguments":{"expression":"x","frameId":0}}))).unwrap();
            }
            if msg["command"] == "evaluate" && msg["success"] == true && msg["body"]["result"] == "10" {
                saw_eval = true;
                in_tx.send(frame(json!({"seq":6,"type":"request","command":"continue","arguments":{"threadId":1}}))).unwrap();
            }
            if msg["event"] == "terminated" {
                saw_terminated = true;
                in_tx.send(frame(json!({"seq":7,"type":"request","command":"disconnect"}))).unwrap();
                break;
            }
        }
        drop(in_tx);

        assert_eq!(session_thread.join().unwrap(), exit::OK);
        assert!(saw_frame, "expected ppl/frame event");
        assert!(saw_stopped, "expected breakpoint stop");
        assert!(saw_eval, "expected x=10 evaluation");
        assert!(saw_terminated, "expected terminated event");
    }
}
