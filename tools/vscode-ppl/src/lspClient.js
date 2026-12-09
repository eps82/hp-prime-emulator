'use strict';

const { spawn } = require('child_process');
const vscode = require('vscode');

const SEMANTIC_TOKEN_LEGEND = new vscode.SemanticTokensLegend(
  [
    'keyword',
    'operator',
    'function',
    'parameter',
    'variable',
    'property',
    'number',
    'string',
    'comment',
    'macro',
    'enumMember',
  ],
  []
);

/**
 * Lightweight zero-dependency LSP 3.17 stdio client for `ppl lsp`.
 */
class PplLspClient {
  /**
   * @param {() => { executable: string, workspaceRoot?: string }} getSettings
   * @param {vscode.DiagnosticCollection} diagnosticCollection
   * @param {vscode.OutputChannel} outputChannel
   * @param {() => void} onDiagnosticsUpdated
   */
  constructor(getSettings, diagnosticCollection, outputChannel, onDiagnosticsUpdated) {
    this.getSettings = getSettings;
    this.diagnosticCollection = diagnosticCollection;
    this.outputChannel = outputChannel;
    this.onDiagnosticsUpdated = onDiagnosticsUpdated;

    this.proc = null;
    this.buffer = Buffer.alloc(0);
    this.nextId = 1;
    this.pending = new Map();
    this.ready = false;
    this.readyPromise = null;
    this.docVersions = new Map();
  }

  /**
   * Start `ppl lsp` and perform the LSP `initialize` handshake.
   * @returns {Promise<boolean>}
   */
  async start() {
    if (this.proc && this.ready) {
      return true;
    }
    if (this.readyPromise) {
      return this.readyPromise;
    }

    this.readyPromise = this._spawnAndInit();
    const ok = await this.readyPromise;
    this.readyPromise = null;
    return ok;
  }

  async _spawnAndInit() {
    const settings = this.getSettings();
    try {
      this.proc = spawn(settings.executable, ['lsp'], {
        cwd: settings.workspaceRoot,
        stdio: ['pipe', 'pipe', 'pipe'],
        windowsHide: true,
      });
    } catch (err) {
      this.outputChannel.appendLine(`[ppl lsp] Failed to spawn: ${err.message}`);
      this.proc = null;
      return false;
    }

    this.buffer = Buffer.alloc(0);

    this.proc.on('error', (err) => {
      this.outputChannel.appendLine(`[ppl lsp] Process error: ${err.message}`);
      this._cleanup();
    });

    this.proc.on('exit', (code) => {
      if (this.ready) {
        this.outputChannel.appendLine(`[ppl lsp] Exited (code ${code}).`);
      }
      this._cleanup();
    });

    this.proc.stderr.on('data', (chunk) => {
      this.outputChannel.append(`[ppl lsp] ${chunk.toString()}`);
    });

    this.proc.stdout.on('data', (chunk) => {
      this._onData(chunk);
    });

    try {
      await this.sendRequest('initialize', {
        processId: process.pid,
        rootUri: settings.workspaceRoot ? vscode.Uri.file(settings.workspaceRoot).toString() : null,
        capabilities: {
          textDocument: {
            completion: { completionItem: { snippetSupport: false } },
            hover: { contentFormat: ['markdown', 'plaintext'] },
            publishDiagnostics: {},
          },
        },
      });
      this.sendNotification('initialized', {});
      this.ready = true;

      // Sync any PPL documents already open.
      for (const doc of vscode.workspace.textDocuments) {
        if (doc.languageId === 'ppl') {
          this.didOpen(doc);
        }
      }
      return true;
    } catch (err) {
      this.outputChannel.appendLine(`[ppl lsp] Initialize failed: ${err.message}`);
      this.stop();
      return false;
    }
  }

  stop() {
    if (this.proc) {
      try {
        this.sendNotification('exit', {});
      } catch {
        // ignore
      }
      try {
        this.proc.kill();
      } catch {
        // ignore
      }
    }
    this._cleanup();
  }

  _cleanup() {
    this.ready = false;
    this.proc = null;
    for (const [, { reject }] of this.pending) {
      reject(new Error('LSP server stopped'));
    }
    this.pending.clear();
  }

  _writeRaw(payload) {
    if (!this.proc || !this.proc.stdin || !this.proc.stdin.writable) {
      return;
    }
    const body = Buffer.from(JSON.stringify(payload), 'utf8');
    const header = Buffer.from(`Content-Length: ${body.length}\r\n\r\n`, 'ascii');
    this.proc.stdin.write(Buffer.concat([header, body]));
  }

  sendRequest(method, params) {
    return new Promise((resolve, reject) => {
      if (!this.proc || !this.proc.stdin || !this.proc.stdin.writable) {
        reject(new Error('LSP server not running'));
        return;
      }
      const id = this.nextId++;
      this.pending.set(id, { resolve, reject });
      this._writeRaw({ jsonrpc: '2.0', id, method, params });
    });
  }

  sendNotification(method, params) {
    this._writeRaw({ jsonrpc: '2.0', method, params });
  }

  _onData(chunk) {
    this.buffer = Buffer.concat([this.buffer, chunk]);
    while (true) {
      const sepIdx = this.buffer.indexOf('\r\n\r\n');
      if (sepIdx === -1) {
        return;
      }
      const headerStr = this.buffer.slice(0, sepIdx).toString('ascii');
      const match = /Content-Length:\s*(\d+)/i.exec(headerStr);
      if (!match) {
        this.buffer = this.buffer.slice(sepIdx + 4);
        continue;
      }
      const contentLength = parseInt(match[1], 10);
      const totalLength = sepIdx + 4 + contentLength;
      if (this.buffer.length < totalLength) {
        return;
      }
      const bodyStr = this.buffer.slice(sepIdx + 4, totalLength).toString('utf8');
      this.buffer = this.buffer.slice(totalLength);

      try {
        const msg = JSON.parse(bodyStr);
        this._handleMessage(msg);
      } catch {
        // ignore malformed frame
      }
    }
  }

  _handleMessage(msg) {
    if (msg.id !== undefined && this.pending.has(msg.id)) {
      const { resolve, reject } = this.pending.get(msg.id);
      this.pending.delete(msg.id);
      if (msg.error) {
        reject(new Error(msg.error.message || 'LSP error'));
      } else {
        resolve(msg.result);
      }
      return;
    }

    if (msg.method === 'textDocument/publishDiagnostics' && msg.params) {
      this._applyDiagnostics(msg.params.uri, msg.params.diagnostics || []);
    }
  }

  _applyDiagnostics(uriStr, lspDiags) {
    let uri;
    try {
      uri = vscode.Uri.parse(uriStr);
    } catch {
      return;
    }
    const vsDiags = lspDiags.map((d) => {
      const start = new vscode.Position(d.range.start.line, d.range.start.character);
      const end = new vscode.Position(d.range.end.line, d.range.end.character);
      const severity =
        d.severity === 2
          ? vscode.DiagnosticSeverity.Warning
          : d.severity === 3
            ? vscode.DiagnosticSeverity.Information
            : d.severity === 4
              ? vscode.DiagnosticSeverity.Hint
              : vscode.DiagnosticSeverity.Error;
      const diag = new vscode.Diagnostic(new vscode.Range(start, end), d.message, severity);
      diag.source = d.source || 'ppl';
      if (d.code !== undefined && d.code !== null) {
        diag.code = d.code;
      }
      return diag;
    });
    this.diagnosticCollection.set(uri, vsDiags);
    this.onDiagnosticsUpdated();
  }

  didOpen(doc) {
    if (!this.ready || doc.languageId !== 'ppl') return;
    const uri = doc.uri.toString();
    const version = doc.version;
    this.docVersions.set(uri, version);
    this.sendNotification('textDocument/didOpen', {
      textDocument: {
        uri,
        languageId: 'ppl',
        version,
        text: doc.getText(),
      },
    });
  }

  didChange(doc) {
    if (!this.ready || doc.languageId !== 'ppl') return;
    const uri = doc.uri.toString();
    const version = doc.version;
    this.docVersions.set(uri, version);
    this.sendNotification('textDocument/didChange', {
      textDocument: { uri, version },
      contentChanges: [{ text: doc.getText() }],
    });
  }

  didSave(doc) {
    if (!this.ready || doc.languageId !== 'ppl') return;
    this.sendNotification('textDocument/didSave', {
      textDocument: { uri: doc.uri.toString() },
      text: doc.getText(),
    });
  }

  didClose(doc) {
    if (!this.ready || doc.languageId !== 'ppl') return;
    const uri = doc.uri.toString();
    this.docVersions.delete(uri);
    this.sendNotification('textDocument/didClose', {
      textDocument: { uri },
    });
  }

  /**
   * Register VS Code language providers backed by this LSP client.
   * @returns {vscode.Disposable[]}
   */
  registerProviders() {
    const selector = { language: 'ppl' };

    const completionProvider = vscode.languages.registerCompletionItemProvider(
      selector,
      {
        provideCompletionItems: async (doc, pos) => {
          if (!this.ready && !(await this.start())) return [];
          try {
            const res = await this.sendRequest('textDocument/completion', {
              textDocument: { uri: doc.uri.toString() },
              position: { line: pos.line, character: pos.character },
            });
            const items = Array.isArray(res) ? res : (res && res.items) || [];
            return items.map((it) => {
              const kind =
                it.kind === 3
                  ? vscode.CompletionItemKind.Function
                  : it.kind === 14
                    ? vscode.CompletionItemKind.Keyword
                    : vscode.CompletionItemKind.Variable;
              const ci = new vscode.CompletionItem(it.label, kind);
              if (it.detail) ci.detail = it.detail;
              return ci;
            });
          } catch {
            return [];
          }
        },
      },
      '.',
      '#'
    );

    const hoverProvider = vscode.languages.registerHoverProvider(selector, {
      provideHover: async (doc, pos) => {
        if (!this.ready && !(await this.start())) return null;
        try {
          const res = await this.sendRequest('textDocument/hover', {
            textDocument: { uri: doc.uri.toString() },
            position: { line: pos.line, character: pos.character },
          });
          if (!res || !res.contents) return null;
          const value =
            typeof res.contents === 'string' ? res.contents : res.contents.value || '';
          if (!value) return null;
          return new vscode.Hover(new vscode.MarkdownString(value));
        } catch {
          return null;
        }
      },
    });

    const symbolProvider = vscode.languages.registerDocumentSymbolProvider(selector, {
      provideDocumentSymbols: async (doc) => {
        if (!this.ready && !(await this.start())) return [];
        try {
          const res = await this.sendRequest('textDocument/documentSymbol', {
            textDocument: { uri: doc.uri.toString() },
          });
          if (!Array.isArray(res)) return [];
          return res.map((s) => {
            const r = new vscode.Range(
              s.range.start.line,
              s.range.start.character,
              s.range.end.line,
              s.range.end.character
            );
            const sr = new vscode.Range(
              s.selectionRange.start.line,
              s.selectionRange.start.character,
              s.selectionRange.end.line,
              s.selectionRange.end.character
            );
            return new vscode.DocumentSymbol(
              s.name,
              s.detail || '',
              vscode.SymbolKind.Function,
              r,
              sr
            );
          });
        } catch {
          return [];
        }
      },
    });

    const definitionProvider = vscode.languages.registerDefinitionProvider(selector, {
      provideDefinition: async (doc, pos) => {
        if (!this.ready && !(await this.start())) return null;
        try {
          const res = await this.sendRequest('textDocument/definition', {
            textDocument: { uri: doc.uri.toString() },
            position: { line: pos.line, character: pos.character },
          });
          if (!res || !res.uri || !res.range) return null;
          const range = new vscode.Range(
            res.range.start.line,
            res.range.start.character,
            res.range.end.line,
            res.range.end.character
          );
          return new vscode.Location(vscode.Uri.parse(res.uri), range);
        } catch {
          return null;
        }
      },
    });

    const semanticTokensProvider = vscode.languages.registerDocumentSemanticTokensProvider(
      selector,
      {
        provideDocumentSemanticTokens: async (doc) => {
          if (!this.ready && !(await this.start())) return null;
          try {
            const res = await this.sendRequest('textDocument/semanticTokens/full', {
              textDocument: { uri: doc.uri.toString() },
            });
            if (!res || !Array.isArray(res.data)) return null;
            return new vscode.SemanticTokens(new Uint32Array(res.data));
          } catch {
            return null;
          }
        },
      },
      SEMANTIC_TOKEN_LEGEND
    );

    return [
      completionProvider,
      hoverProvider,
      symbolProvider,
      definitionProvider,
      semanticTokensProvider,
    ];
  }
}

module.exports = { PplLspClient };
