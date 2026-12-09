//! `ppl lsp`: Language Server Protocol (3.17) server over stdio.
//!
//! Wraps `ppl-syntax` and `ppl-compiler` directly with zero external LSP crate
//! dependencies: live diagnostics on edit, autocomplete, hover docs, document
//! symbols (Outline), go-to-definition, and semantic highlighting.

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter};

use clap::Args;
use ppl_compiler::builtins::BUILTINS;
use ppl_compiler::catalog;
use ppl_compiler::highlight::{TokenKind, analyze};
use ppl_compiler::{CompileOptions, compile_source, is_system_variable};
use ppl_syntax::{Severity, SourceFile};
use serde_json::{Value, json};

use super::common::exit;
use super::stdio_rpc::{read_message, write_message};

#[derive(Args, Debug, Default)]
pub struct LspOpts {}

const SEMANTIC_TOKEN_TYPES: &[&str] = &[
    "keyword",   // 0
    "operator",  // 1
    "function",  // 2
    "parameter", // 3
    "variable",  // 4
    "property",  // 5 (system variable)
    "number",    // 6
    "string",    // 7
    "comment",   // 8
    "macro",     // 9 (pragma / cas block)
    "enumMember",// 10 (constants)
];

const PPL_KEYWORDS: &[&str] = &[
    "EXPORT", "LOCAL", "BEGIN", "END", "IF", "THEN", "ELSE", "CASE", "DEFAULT", "IFERR", "FOR",
    "FROM", "TO", "DOWNTO", "STEP", "DO", "WHILE", "REPEAT", "UNTIL", "RETURN", "BREAK",
    "CONTINUE", "KILL", "KEY", "AND", "OR", "XOR", "NOT", "MOD", "DIV",
];

struct LspState {
    docs: HashMap<String, String>,
    shutdown: bool,
}

impl LspState {
    fn new() -> Self {
        Self {
            docs: HashMap::new(),
            shutdown: false,
        }
    }

    fn handle_message(&mut self, msg: Value) -> (Vec<Value>, bool) {
        let mut out = Vec::new();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                let result = json!({
                    "capabilities": {
                        "textDocumentSync": 1,
                        "completionProvider": {
                            "triggerCharacters": [".", "#"]
                        },
                        "hoverProvider": true,
                        "documentSymbolProvider": true,
                        "definitionProvider": true,
                        "semanticTokensProvider": {
                            "legend": {
                                "tokenTypes": SEMANTIC_TOKEN_TYPES,
                                "tokenModifiers": []
                            },
                            "full": true
                        }
                    },
                    "serverInfo": {
                        "name": "ppl-lsp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                });
                if let Some(id) = id {
                    out.push(ok_response(id, result));
                }
            }
            "initialized" => {}
            "shutdown" => {
                self.shutdown = true;
                if let Some(id) = id {
                    out.push(ok_response(id, Value::Null));
                }
            }
            "exit" => {
                return (out, true);
            }
            "textDocument/didOpen" => {
                if let Some(td) = params.get("textDocument")
                    && let (Some(uri), Some(text)) = (
                        td.get("uri").and_then(Value::as_str),
                        td.get("text").and_then(Value::as_str),
                    )
                {
                    self.docs.insert(uri.to_owned(), text.to_owned());
                    out.push(publish_diagnostics_notification(uri, text));
                }
            }
            "textDocument/didChange" => {
                if let Some(uri) = params
                    .get("textDocument")
                    .and_then(|td| td.get("uri"))
                    .and_then(Value::as_str)
                    && let Some(changes) = params.get("contentChanges").and_then(Value::as_array)
                    && let Some(last) = changes.last()
                    && let Some(text) = last.get("text").and_then(Value::as_str)
                {
                    self.docs.insert(uri.to_owned(), text.to_owned());
                    out.push(publish_diagnostics_notification(uri, text));
                }
            }
            "textDocument/didSave" => {
                if let Some(uri) = params
                    .get("textDocument")
                    .and_then(|td| td.get("uri"))
                    .and_then(Value::as_str)
                {
                    if let Some(text) = params.get("text").and_then(Value::as_str) {
                        self.docs.insert(uri.to_owned(), text.to_owned());
                    }
                    if let Some(text) = self.docs.get(uri) {
                        out.push(publish_diagnostics_notification(uri, text));
                    }
                }
            }
            "textDocument/didClose" => {
                if let Some(uri) = params
                    .get("textDocument")
                    .and_then(|td| td.get("uri"))
                    .and_then(Value::as_str)
                {
                    self.docs.remove(uri);
                    out.push(json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": { "uri": uri, "diagnostics": [] }
                    }));
                }
            }
            "textDocument/completion" => {
                if let Some(id) = id {
                    let uri = params
                        .get("textDocument")
                        .and_then(|td| td.get("uri"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let text = self.docs.get(uri).map(String::as_str).unwrap_or("");
                    out.push(ok_response(id, build_completions(text)));
                }
            }
            "textDocument/hover" => {
                if let Some(id) = id {
                    let result = self
                        .doc_and_pos(&params)
                        .and_then(|(text, line, character)| build_hover(text, line, character))
                        .unwrap_or(Value::Null);
                    out.push(ok_response(id, result));
                }
            }
            "textDocument/documentSymbol" => {
                if let Some(id) = id {
                    let uri = params
                        .get("textDocument")
                        .and_then(|td| td.get("uri"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let text = self.docs.get(uri).map(String::as_str).unwrap_or("");
                    out.push(ok_response(id, build_document_symbols(text)));
                }
            }
            "textDocument/definition" => {
                if let Some(id) = id {
                    let uri = params
                        .get("textDocument")
                        .and_then(|td| td.get("uri"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let result = self
                        .doc_and_pos(&params)
                        .and_then(|(text, line, character)| {
                            build_definition(uri, text, line, character)
                        })
                        .unwrap_or(Value::Null);
                    out.push(ok_response(id, result));
                }
            }
            "textDocument/semanticTokens/full" => {
                if let Some(id) = id {
                    let uri = params
                        .get("textDocument")
                        .and_then(|td| td.get("uri"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let text = self.docs.get(uri).map(String::as_str).unwrap_or("");
                    out.push(ok_response(id, build_semantic_tokens(text)));
                }
            }
            _ => {
                if let Some(id) = id {
                    out.push(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": format!("Method not found: {method}") }
                    }));
                }
            }
        }

        (out, false)
    }

    fn doc_and_pos(&self, params: &Value) -> Option<(&str, usize, usize)> {
        let uri = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)?;
        let pos = params.get("position")?;
        let line = pos.get("line").and_then(Value::as_u64)? as usize;
        let character = pos.get("character").and_then(Value::as_u64)? as usize;
        let text = self.docs.get(uri)?.as_str();
        Some((text, line, character))
    }
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

/// Convert a byte offset in `text` to an LSP 0-based `(line, utf16_col)`.
fn byte_to_lsp_pos(text: &str, byte_offset: usize) -> (u32, u32) {
    let clamped = byte_offset.min(text.len());
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (idx, ch) in text[..clamped].char_indices() {
        if ch == '\n' {
            line += 1;
            line_start = idx + 1;
        }
    }
    let col = text[line_start..clamped]
        .chars()
        .map(|c| c.len_utf16() as u32)
        .sum();
    (line, col)
}

/// Convert an LSP 0-based `(line, utf16_col)` to a byte offset in `text`.
fn lsp_pos_to_byte(text: &str, target_line: usize, target_col: usize) -> Option<usize> {
    let mut current_line = 0usize;
    let mut line_start = 0usize;
    if target_line > 0 {
        for (idx, ch) in text.char_indices() {
            if ch == '\n' {
                current_line += 1;
                line_start = idx + 1;
                if current_line == target_line {
                    break;
                }
            }
        }
        if current_line != target_line {
            return None;
        }
    }

    let rest = &text[line_start..];
    let line_end = rest.find('\n').unwrap_or(rest.len());
    let line_str = &rest[..line_end];

    let mut utf16 = 0usize;
    for (idx, ch) in line_str.char_indices() {
        if utf16 >= target_col {
            return Some(line_start + idx);
        }
        utf16 += ch.len_utf16();
    }
    Some(line_start + line_str.len())
}

/// Extract the PPL identifier around `(line, character)`.
fn word_at_position(text: &str, line: usize, character: usize) -> Option<String> {
    let offset = lsp_pos_to_byte(text, line, character)?;
    let bytes = text.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'.';

    let mut start = offset.min(bytes.len());
    while start > 0 && is_ident(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = offset.min(bytes.len());
    while end < bytes.len() && is_ident(bytes[end]) {
        end += 1;
    }
    if start >= end {
        return None;
    }
    let word = text[start..end].trim_matches('.');
    if word.is_empty() {
        None
    } else {
        Some(word.to_owned())
    }
}

fn publish_diagnostics_notification(uri: &str, text: &str) -> Value {
    let file = SourceFile::new(uri.to_owned(), text.to_owned());
    let (_, diags) = compile_source(&file, &CompileOptions::default());

    let items: Vec<Value> = diags
        .items
        .iter()
        .map(|d| {
            let (sl, sc) = byte_to_lsp_pos(text, d.span.start as usize);
            let end_byte = (d.span.end as usize).max((d.span.start as usize).saturating_add(1));
            let (el, ec) = byte_to_lsp_pos(text, end_byte);
            let severity = match d.severity {
                Severity::Error => 1,
                Severity::Warning => 2,
                Severity::Note => 3,
            };
            let message = match &d.hint {
                Some(hint) if !hint.is_empty() => format!("{}\nHint: {hint}", d.message),
                _ => d.message.clone(),
            };
            json!({
                "range": {
                    "start": { "line": sl, "character": sc },
                    "end": { "line": el, "character": ec }
                },
                "severity": severity,
                "code": d.code,
                "source": "ppl",
                "message": message
            })
        })
        .collect();

    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {
            "uri": uri,
            "diagnostics": items
        }
    })
}

fn build_completions(text: &str) -> Value {
    let analysis = analyze(text);
    let mut items = Vec::with_capacity(BUILTINS.len() + 64);

    // 1. User-defined functions, globals, locals
    for func in &analysis.symbols.functions {
        let sig = format!("{}({})", func.name, func.params.join(", "));
        items.push(json!({
            "label": func.name,
            "kind": 3, // Function
            "detail": if func.exported { format!("EXPORT {sig}") } else { sig },
        }));
    }
    for g in &analysis.symbols.globals {
        items.push(json!({
            "label": g,
            "kind": 6, // Variable
            "detail": "Program global variable",
        }));
    }
    for l in &analysis.symbols.locals {
        items.push(json!({
            "label": l,
            "kind": 6, // Variable
            "detail": "Local variable",
        }));
    }

    // 2. Keywords
    for &kw in PPL_KEYWORDS {
        items.push(json!({
            "label": kw,
            "kind": 14, // Keyword
            "detail": "PPL keyword",
        }));
    }

    // 3. Built-in commands
    for spec in BUILTINS {
        items.push(json!({
            "label": spec.name,
            "kind": 3, // Function
            "detail": format!(
                "{} | args: {} | {}",
                spec.category.as_str(),
                spec.arity_text(),
                spec.status.as_str()
            ),
        }));
    }

    // 4. Documented catalog commands
    for entry in catalog::entries() {
        items.push(json!({
            "label": entry.name,
            "kind": 3, // Function
            "detail": format!("HP Prime {} (not yet emulated)", entry.kind.label()),
        }));
    }

    json!({
        "isIncomplete": false,
        "items": items
    })
}

fn build_hover(text: &str, line: usize, character: usize) -> Option<Value> {
    let word = word_at_position(text, line, character)?;
    let analysis = analyze(text);

    // User function?
    if let Some(func) = analysis
        .symbols
        .functions
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(&word))
    {
        let prefix = if func.exported { "EXPORT " } else { "" };
        let md = format!(
            "```ppl\n{}{}({})\n```\nUser-defined function in this file.",
            prefix,
            func.name,
            func.params.join(", ")
        );
        return Some(json!({ "contents": { "kind": "markdown", "value": md } }));
    }

    // Built-in command?
    if let Some(spec) = BUILTINS
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(&word))
    {
        let ref_note = if spec.ref_args > 0 {
            format!("\n- Output reference args: first {}", spec.ref_args)
        } else {
            String::new()
        };
        let md = format!(
            "```ppl\n{}  // args: {}\n```\n- Category: `{}`\n- Emulator status: `{}`{}",
            spec.name,
            spec.arity_text(),
            spec.category.as_str(),
            spec.status.as_str(),
            ref_note
        );
        return Some(json!({ "contents": { "kind": "markdown", "value": md } }));
    }

    // Catalog command?
    if let Some(entry) = catalog::lookup_case_insensitive(&word) {
        let md = format!(
            "```ppl\n{}\n```\nDocumented HP Prime {} ({}).\n\n*Recognized by compiler; not yet implemented in the native emulator.*",
            entry.name,
            entry.kind.label(),
            catalog::SOURCE
        );
        return Some(json!({ "contents": { "kind": "markdown", "value": md } }));
    }

    // System variable?
    if is_system_variable(&word) {
        let md = format!("```ppl\n{word}\n```\nBuilt-in HP Prime calculator system variable.");
        return Some(json!({ "contents": { "kind": "markdown", "value": md } }));
    }

    None
}

fn build_document_symbols(text: &str) -> Value {
    let analysis = analyze(text);
    let mut syms = Vec::new();

    for func in &analysis.symbols.functions {
        let (sl, sc) = byte_to_lsp_pos(text, func.offset);
        let (el, ec) = byte_to_lsp_pos(text, func.offset + func.name.len());
        let range = json!({
            "start": { "line": sl, "character": sc },
            "end": { "line": el, "character": ec }
        });
        syms.push(json!({
            "name": func.name,
            "detail": format!("({})", func.params.join(", ")),
            "kind": 12, // Function
            "range": range,
            "selectionRange": range
        }));
    }

    Value::Array(syms)
}

fn build_definition(uri: &str, text: &str, line: usize, character: usize) -> Option<Value> {
    let word = word_at_position(text, line, character)?;
    let analysis = analyze(text);
    let func = analysis
        .symbols
        .functions
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(&word))?;
    let (sl, sc) = byte_to_lsp_pos(text, func.offset);
    let (el, ec) = byte_to_lsp_pos(text, func.offset + func.name.len());
    Some(json!({
        "uri": uri,
        "range": {
            "start": { "line": sl, "character": sc },
            "end": { "line": el, "character": ec }
        }
    }))
}

fn token_type_index(kind: TokenKind) -> Option<u32> {
    match kind {
        TokenKind::Keyword => Some(0),
        TokenKind::Operator | TokenKind::OperatorKeyword => Some(1),
        TokenKind::Command | TokenKind::CasCommand | TokenKind::UserFunction => Some(2),
        TokenKind::Parameter => Some(3),
        TokenKind::Variable => Some(4),
        TokenKind::SystemVariable => Some(5),
        TokenKind::Number => Some(6),
        TokenKind::String | TokenKind::StringEscape | TokenKind::Symbolic => Some(7),
        TokenKind::Comment => Some(8),
        TokenKind::Pragma | TokenKind::CasBlock => Some(9),
        TokenKind::Constant => Some(10),
        TokenKind::Plain
        | TokenKind::Punctuation
        | TokenKind::Bracket
        | TokenKind::InvalidString
        | TokenKind::Error => None,
    }
}

fn build_semantic_tokens(text: &str) -> Value {
    let analysis = analyze(text);
    let mut data: Vec<u32> = Vec::new();
    let mut prev_line = 0u32;
    let mut prev_col = 0u32;

    for span in &analysis.spans {
        let Some(ty) = token_type_index(span.kind) else {
            continue;
        };
        if span.start >= span.end || span.end > text.len() {
            continue;
        }
        let slice = &text[span.start..span.end];
        let mut cur_offset = span.start;
        for part in slice.split('\n') {
            let utf16_len: u32 = part.chars().map(|c| c.len_utf16() as u32).sum();
            if utf16_len > 0 {
                let (line, col) = byte_to_lsp_pos(text, cur_offset);
                let delta_line = line.saturating_sub(prev_line);
                let delta_start = if delta_line == 0 {
                    col.saturating_sub(prev_col)
                } else {
                    col
                };
                data.extend_from_slice(&[delta_line, delta_start, utf16_len, ty, 0]);
                prev_line = line;
                prev_col = col;
            }
            cur_offset += part.len() + 1;
        }
    }

    json!({ "data": data })
}

pub fn run(_opts: LspOpts) -> u8 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    let mut state = LspState::new();

    loop {
        match read_message(&mut reader) {
            Ok(Some(msg)) => {
                let (responses, should_exit) = state.handle_message(msg);
                for resp in responses {
                    if write_message(&mut writer, &resp).is_err() {
                        return exit::IO;
                    }
                }
                if should_exit {
                    return if state.shutdown { exit::OK } else { 1 };
                }
            }
            Ok(None) => return exit::OK,
            Err(_) => return exit::IO,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_lifecycle_diagnostics_and_navigation() {
        let mut state = LspState::new();

        // 1. Initialize
        let (res, quit) = state.handle_message(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        }));
        assert!(!quit);
        assert_eq!(res.len(), 1);
        assert!(res[0]["result"]["capabilities"]["hoverProvider"].as_bool().unwrap());

        // 2. Open valid document
        let src = "EXPORT DEMO(x)\nBEGIN\n  PRINT(x);\n  RETURN x + 1;\nEND;\n";
        let (res, _) = state.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": { "uri": "file:///demo.hpprgm", "text": src }
            }
        }));
        assert_eq!(res[0]["method"], "textDocument/publishDiagnostics");
        assert_eq!(res[0]["params"]["diagnostics"].as_array().unwrap().len(), 0);

        // 3. Hover over PRINT
        let (res, _) = state.handle_message(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": "file:///demo.hpprgm" },
                "position": { "line": 2, "character": 4 }
            }
        }));
        let hover = res[0]["result"]["contents"]["value"].as_str().unwrap();
        assert!(hover.contains("PRINT"));

        // 4. Document symbols
        let (res, _) = state.handle_message(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/documentSymbol",
            "params": { "textDocument": { "uri": "file:///demo.hpprgm" } }
        }));
        let syms = res[0]["result"].as_array().unwrap();
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0]["name"], "DEMO");

        // 5. Edit with syntax error -> live diagnostic
        let (res, _) = state.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": "file:///demo.hpprgm" },
                "contentChanges": [{ "text": "EXPORT DEMO() BEGIN LOCAL x; x := 1 + ; END;" }]
            }
        }));
        let diags = res[0]["params"]["diagnostics"].as_array().unwrap();
        assert!(!diags.is_empty());
        assert_eq!(diags[0]["severity"], 1);
    }
}
