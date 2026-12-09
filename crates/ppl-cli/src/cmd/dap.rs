//! `ppl dap`: Debug Adapter Protocol (DAP) server over stdio.
//!
//! Enables native VS Code debugging (gutter breakpoints, Step Over/Into/Out,
//! Call Stack, Locals/Globals Variables view, Watch/Hover evaluation, and live
//! Debug Console output) directly on top of `ppl_vm::Debugger`.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use clap::Args;
use ppl_compiler::{CompileOptions, compile_source};
use ppl_gui::ide::execution::controller::{DebugCommand, DebugPauseSnapshot, VmBridge};
use ppl_gui::{GuiAppConfig, WorkerConfig, WorkerOutcome, run_gui_session};
use ppl_syntax::{SourceFile, Span};
use ppl_vm::{
    AngleMode, DebugAction, Debugger, HeadlessHost, Limits, Machine, Settings, Value,
    parse_key_script,
};
use serde_json::{Value as Json, json};

use super::common::{self, exit};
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
        angle,
        keys,
        inputs,
        choices,
    })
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
}
