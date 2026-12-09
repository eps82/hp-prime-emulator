'use strict';

const { spawn } = require('child_process');
const path = require('path');
const vscode = require('vscode');
const { detectDefaultEntrySignature } = require('./pplRunner');

/**
 * Exact HP Prime G1 51-key geometry transcribed from
 * `crates/ppl-gui/src/ide/keypad/definitions.rs` (381x797 reference space).
 */
const HP_PRIME_KEYS = [
  { code: 0, label: 'Apps', secondary: 'Info', alpha: '', bounds: [26, 324, 74, 365], cls: 'k-dark' },
  { code: 1, label: 'Symb', secondary: 'Setup', alpha: '', bounds: [78, 321, 128, 350], cls: 'k-top' },
  { code: 2, label: '▲', secondary: '', alpha: '', bounds: [174, 321, 201, 355], cls: 'k-dpad' },
  { code: 3, label: 'Help', secondary: 'User', alpha: '', bounds: [242, 321, 293, 350], cls: 'k-top' },
  { code: 4, label: 'Esc', secondary: 'Clear', alpha: '', bounds: [298, 324, 347, 365], cls: 'k-dark' },
  { code: 5, label: 'Home', secondary: 'Settings', alpha: '', bounds: [26, 370, 74, 408], cls: 'k-dark' },
  { code: 6, label: 'Plot', secondary: 'Setup', alpha: '', bounds: [78, 354, 128, 379], cls: 'k-top' },
  { code: 7, label: '◀', secondary: '', alpha: '', bounds: [140, 354, 177, 379], cls: 'k-dpad' },
  { code: 8, label: '▶', secondary: '', alpha: '', bounds: [197, 354, 232, 379], cls: 'k-dpad' },
  { code: 9, label: 'View', secondary: 'Copy', alpha: '', bounds: [242, 354, 293, 379], cls: 'k-top' },
  { code: 10, label: 'CAS', secondary: 'Settings', alpha: '', bounds: [298, 371, 347, 408], cls: 'k-dark' },
  { code: 11, label: 'Num', secondary: 'Setup', alpha: '', bounds: [78, 383, 128, 410], cls: 'k-top' },
  { code: 12, label: '▼', secondary: '', alpha: '', bounds: [174, 377, 201, 410], cls: 'k-dpad' },
  { code: 13, label: 'Menu', secondary: 'Paste', alpha: '', bounds: [242, 383, 293, 410], cls: 'k-top' },
  { code: 14, label: 'Vars', secondary: 'Chars', alpha: 'A', bounds: [26, 425, 74, 465], cls: 'k-sci' },
  { code: 15, label: 'Toolbox', secondary: 'Mem', alpha: 'B', bounds: [78, 425, 128, 465], cls: 'k-sci' },
  { code: 16, label: 'Tmpl', secondary: 'Units', alpha: 'C', bounds: [134, 425, 183, 465], cls: 'k-sci' },
  { code: 17, label: 'x t θ n', secondary: 'Define', alpha: 'D', bounds: [187, 425, 236, 465], cls: 'k-sci' },
  { code: 18, label: 'a b/c', secondary: '° ′ ″', alpha: 'E', bounds: [242, 425, 293, 465], cls: 'k-sci' },
  { code: 19, label: '⌫', secondary: 'Del', alpha: '', bounds: [298, 425, 347, 465], cls: 'k-sci' },
  { code: 20, label: 'xʸ', secondary: 'ʸ√', alpha: 'F', bounds: [26, 471, 74, 509], cls: 'k-sci' },
  { code: 21, label: 'SIN', secondary: 'ASIN', alpha: 'G', bounds: [78, 471, 128, 509], cls: 'k-sci' },
  { code: 22, label: 'COS', secondary: 'ACOS', alpha: 'H', bounds: [134, 471, 183, 509], cls: 'k-sci' },
  { code: 23, label: 'TAN', secondary: 'ATAN', alpha: 'I', bounds: [187, 471, 236, 509], cls: 'k-sci' },
  { code: 24, label: 'LN', secondary: 'eˣ', alpha: 'J', bounds: [242, 471, 293, 509], cls: 'k-sci' },
  { code: 25, label: 'LOG', secondary: '10ˣ', alpha: 'K', bounds: [298, 471, 347, 509], cls: 'k-sci' },
  { code: 26, label: 'x²', secondary: '√', alpha: 'L', bounds: [26, 516, 74, 555], cls: 'k-sci' },
  { code: 27, label: '+/−', secondary: '|x|', alpha: 'M', bounds: [78, 516, 128, 555], cls: 'k-sci' },
  { code: 28, label: '( )', secondary: '!', alpha: 'N', bounds: [134, 516, 183, 555], cls: 'k-sci' },
  { code: 29, label: ',', secondary: 'Eval', alpha: 'O', bounds: [187, 516, 236, 555], cls: 'k-sci' },
  { code: 30, label: 'Enter', secondary: '≈', alpha: '', bounds: [242, 516, 347, 555], cls: 'k-enter' },
  { code: 31, label: 'EEX', secondary: 'Sto▸', alpha: 'P', bounds: [26, 561, 74, 600], cls: 'k-sci' },
  { code: 32, label: '7', secondary: 'List', alpha: 'Q', bounds: [78, 561, 144, 600], cls: 'k-num' },
  { code: 33, label: '8', secondary: '{ }', alpha: 'R', bounds: [153, 561, 219, 600], cls: 'k-num' },
  { code: 34, label: '9', secondary: '! ∞ →', alpha: 'S', bounds: [229, 561, 293, 600], cls: 'k-num' },
  { code: 35, label: '÷', secondary: 'x⁻¹', alpha: 'T', bounds: [298, 561, 347, 600], cls: 'k-op' },
  { code: 36, label: 'ALPHA', secondary: 'alpha', alpha: '', bounds: [26, 607, 74, 645], cls: 'k-alpha' },
  { code: 37, label: '4', secondary: 'Matrix', alpha: 'U', bounds: [78, 607, 144, 645], cls: 'k-num' },
  { code: 38, label: '5', secondary: '[ ]', alpha: 'V', bounds: [153, 607, 219, 645], cls: 'k-num' },
  { code: 39, label: '6', secondary: '≤ ≥ ≠', alpha: 'W', bounds: [229, 607, 293, 645], cls: 'k-num' },
  { code: 40, label: '×', secondary: '∠', alpha: 'X', bounds: [298, 607, 347, 645], cls: 'k-op' },
  { code: 41, label: 'Shift', secondary: '', alpha: '', bounds: [26, 650, 74, 693], cls: 'k-shift' },
  { code: 42, label: '1', secondary: 'Program', alpha: 'Y', bounds: [78, 650, 144, 693], cls: 'k-num' },
  { code: 43, label: '2', secondary: 'i', alpha: 'Z', bounds: [153, 650, 219, 693], cls: 'k-num' },
  { code: 44, label: '3', secondary: 'π', alpha: '#', bounds: [229, 650, 293, 693], cls: 'k-num' },
  { code: 45, label: '−', secondary: 'Base', alpha: ':', bounds: [298, 650, 347, 693], cls: 'k-op' },
  { code: 46, label: 'On', secondary: 'Off', alpha: '', bounds: [26, 698, 74, 735], cls: 'k-on' },
  { code: 47, label: '0', secondary: 'Notes', alpha: '"', bounds: [78, 698, 143, 735], cls: 'k-num' },
  { code: 48, label: '•', secondary: '=', alpha: '', bounds: [153, 698, 219, 735], cls: 'k-num' },
  { code: 49, label: '␣', secondary: '_', alpha: '', bounds: [229, 698, 293, 735], cls: 'k-num' },
  { code: 50, label: '+', secondary: 'Ans', alpha: ';', bounds: [298, 698, 347, 735], cls: 'k-op' },
];

/**
 * VS Code WebviewViewProvider for the embedded photorealistic HP Prime side panel.
 */
class CalculatorPanelProvider {
  /**
   * @param {(docPath?: string) => { executable: string, workspaceRoot?: string, angleMode: string }} getSettings
   * @param {vscode.OutputChannel} outputChannel
   * @param {(executable: string) => void} notifyMissingExecutable
   */
  constructor(getSettings, outputChannel, notifyMissingExecutable) {
    this.getSettings = getSettings;
    this.outputChannel = outputChannel;
    this.notifyMissingExecutable = notifyMissingExecutable;
    /** @type {vscode.WebviewView | null} */
    this.view = null;
    /** @type {vscode.DebugSession | null} */
    this.activeDebugSession = null;
    this.proc = null;
    this.stdoutBuf = '';
    this.lastFile = null;
  }

  /**
   * Forward an event payload directly into the Webview (used by DAP panel mode).
   * @param {object} ev
   */
  postEvent(ev) {
    if (this.view) {
      this.view.webview.postMessage(ev);
    }
  }

  /**
   * Attach a running `hp-prime-ppl` DAP debug session so keypad/touch/dialog
   * input routes to the debugger instead of `ppl serve`.
   * @param {vscode.DebugSession} session
   */
  async attachDebugSession(session) {
    this.activeDebugSession = session;
    // Reveal the docked panel if not yet created/visible
    if (!this.view || !this.view.visible) {
      await vscode.commands.executeCommand('hpPrimePpl.calculatorView.focus');
    }
    const prog = session.configuration && session.configuration.program
      ? path.basename(session.configuration.program)
      : 'program';
    this.postEvent({
      type: 'status',
      text: `Debugging ${prog}...`,
      running: true,
    });
  }

  /**
   * Detach when the DAP debug session terminates.
   * @param {vscode.DebugSession} session
   */
  detachDebugSession(session) {
    if (this.activeDebugSession && this.activeDebugSession.id === session.id) {
      this.activeDebugSession = null;
      this.postEvent({
        type: 'status',
        text: 'Debug session ended — ready',
        running: false,
      });
    }
  }

  /**
   * @param {vscode.WebviewView} webviewView
   */
  resolveWebviewView(webviewView) {
    this.view = webviewView;
    webviewView.webview.options = { enableScripts: true };
    webviewView.webview.html = this._buildHtml();

    webviewView.onDidDispose(() => {
      this.view = null;
      this.stopServer();
    });

    webviewView.webview.onDidReceiveMessage(async (msg) => {
      if (!msg || typeof msg !== 'object') return;
      switch (msg.type) {
        case 'runActive':
          await this.runActiveFile();
          break;
        case 'debugActive':
          await vscode.commands.executeCommand('workbench.action.debug.start');
          break;
        case 'sendActive':
          await vscode.commands.executeCommand('hpPrimePpl.deviceSend');
          break;
        case 'stop':
          if (this.activeDebugSession) {
            await vscode.debug.stopDebugging(this.activeDebugSession);
          } else {
            this._sendToServer({ type: 'stop' });
          }
          break;
        case 'key':
          if (this.activeDebugSession) {
            this.activeDebugSession
              .customRequest('ppl/key', { code: msg.code, down: !!msg.down })
              .then(undefined, () => {});
          } else {
            this._sendToServer({ type: 'key', code: msg.code, down: !!msg.down });
          }
          break;
        case 'touch':
          if (this.activeDebugSession) {
            this.activeDebugSession
              .customRequest('ppl/touch', { x: msg.x, y: msg.y, down: !!msg.down })
              .then(undefined, () => {});
          } else {
            this._sendToServer({
              type: 'touch',
              x: msg.x,
              y: msg.y,
              down: !!msg.down,
            });
          }
          break;
        case 'dialog_reply':
          if (this.activeDebugSession) {
            this.activeDebugSession
              .customRequest('ppl/dialogReply', msg)
              .then(undefined, () => {});
          } else {
            this._sendToServer(msg);
          }
          break;
        default:
          break;
      }
    });

    this._ensureServer();
  }

  _ensureServer(docPath) {
    if (this.proc && !this.proc.killed) {
      return true;
    }
    const settings = this.getSettings(docPath);
    try {
      this.proc = spawn(settings.executable, ['serve'], {
        cwd: settings.workspaceRoot,
        stdio: ['pipe', 'pipe', 'pipe'],
        windowsHide: true,
      });
    } catch (err) {
      this.outputChannel.appendLine(`[ppl serve] Failed to spawn: ${err.message}`);
      this.proc = null;
      return false;
    }

    this.stdoutBuf = '';

    this.proc.on('error', (err) => {
      if (err.code === 'ENOENT') {
        this.notifyMissingExecutable(settings.executable);
      } else {
        this.outputChannel.appendLine(`[ppl serve] Process error: ${err.message}`);
      }
      this.proc = null;
    });

    this.proc.on('exit', () => {
      this.proc = null;
    });

    this.proc.stderr.on('data', (chunk) => {
      this.outputChannel.append(`[ppl serve] ${chunk.toString()}`);
    });

    this.proc.stdout.on('data', (chunk) => {
      this.stdoutBuf += chunk.toString('utf8');
      let nl;
      while ((nl = this.stdoutBuf.indexOf('\n')) !== -1) {
        const line = this.stdoutBuf.slice(0, nl).trim();
        this.stdoutBuf = this.stdoutBuf.slice(nl + 1);
        if (!line) continue;
        try {
          const ev = JSON.parse(line);
          if (ev.type === 'print' && typeof ev.text === 'string') {
            this.outputChannel.appendLine(`[panel] ${ev.text}`);
          }
          if (this.view) {
            this.view.webview.postMessage(ev);
          }
        } catch {
          // ignore malformed line
        }
      }
    });

    return true;
  }

  _sendToServer(payload) {
    if (!this.proc || !this.proc.stdin || !this.proc.stdin.writable) {
      return;
    }
    try {
      this.proc.stdin.write(`${JSON.stringify(payload)}\n`);
    } catch {
      // ignore write errors during shutdown
    }
  }

  stopServer() {
    if (this.proc) {
      this._sendToServer({ type: 'quit' });
      try {
        this.proc.kill();
      } catch {
        // ignore
      }
      this.proc = null;
    }
  }

  /**
   * Focus the calculator view and run the currently active PPL file inside it.
   */
  async runActiveFile() {
    const editor = vscode.window.activeTextEditor;
    let doc = null;
    if (editor && editor.document.languageId === 'ppl' && !editor.document.isUntitled) {
      doc = editor.document;
    } else if (this.lastFile) {
      try {
        doc = await vscode.workspace.openTextDocument(this.lastFile);
      } catch {
        doc = null;
      }
    }
    if (!doc) {
      vscode.window.showWarningMessage(
        'HP Prime PPL: Open a saved .hpprgm or .ppl file to run in the calculator panel.'
      );
      return;
    }
    if (doc.isDirty) {
      const saved = await doc.save();
      if (!saved) return;
    }

    this.lastFile = doc.uri.fsPath;
    await vscode.commands.executeCommand('hpPrimePpl.calculatorView.focus');

    if (!this._ensureServer(doc.uri.fsPath)) {
      return;
    }

    const sig = detectDefaultEntrySignature(doc.getText(), doc.uri.fsPath);
    let argsStr = '';
    if (sig && sig.params.length > 0) {
      const input = await vscode.window.showInputBox({
        prompt: `Arguments for ${sig.name}(${sig.params.join(', ')}) in PPL syntax`,
        placeHolder: sig.params.map(() => '0').join(', '),
      });
      if (input === undefined) return;
      argsStr = input;
    }

    const settings = this.getSettings(doc.uri.fsPath);
    this._sendToServer({
      type: 'run',
      file: doc.uri.fsPath,
      entry: sig ? sig.name : undefined,
      args: argsStr || undefined,
      angle: settings.angleMode,
    });

    if (this.view) {
      this.view.webview.postMessage({
        type: 'status',
        text: `Running ${path.basename(doc.uri.fsPath)}...`,
        running: true,
      });
    }
  }

  _buildHtml() {
    const keysJson = JSON.stringify(HP_PRIME_KEYS);
    return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<style>
  * { box-sizing: border-box; user-select: none; -webkit-user-select: none; }
  html, body {
    margin: 0;
    padding: 0;
    background: var(--vscode-sideBar-background, #181a1f);
    color: var(--vscode-foreground, #e5e7eb);
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    overflow-x: hidden;
  }
  .toolbar {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 6px 8px;
    border-bottom: 1px solid var(--vscode-panel-border, #2b2f38);
    background: var(--vscode-sideBarSectionHeader-background, #1e2128);
  }
  .tb-btn {
    background: var(--vscode-button-secondaryBackground, #2d323d);
    color: var(--vscode-button-secondaryForeground, #e5e7eb);
    border: 1px solid rgba(255,255,255,0.08);
    border-radius: 4px;
    padding: 3px 8px;
    font-size: 11px;
    font-weight: 600;
    cursor: pointer;
    white-space: nowrap;
  }
  .tb-btn:hover { filter: brightness(1.15); }
  .tb-btn.primary {
    background: var(--vscode-button-background, #0e639c);
    color: var(--vscode-button-foreground, #ffffff);
  }
  .tb-btn.danger {
    background: #8b2635;
    color: #fff;
  }
  .status-bar {
    font-size: 11px;
    padding: 4px 8px;
    color: var(--vscode-descriptionForeground, #9ca3af);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    border-bottom: 1px solid var(--vscode-panel-border, #2b2f38);
  }
  .status-bar.running { color: #4ade80; }
  .status-bar.error { color: #f87171; }
  .stage {
    padding: 8px;
    display: flex;
    justify-content: center;
  }

  /* Photorealistic HP Prime G1 Housing (exact 381x797 proportions) */
  .calc-body {
    position: relative;
    width: 100%;
    max-width: 381px;
    aspect-ratio: 381 / 797;
    border-radius: 5.5% / 2.6%;
    background:
      linear-gradient(155deg, rgba(255,255,255,0.14) 0%, rgba(255,255,255,0.02) 22%, rgba(0,0,0,0.22) 100%),
      linear-gradient(90deg, #272b33 0%, #3a404b 12%, #2c313a 50%, #3a404b 88%, #23272f 100%);
    box-shadow:
      0 14px 32px rgba(0,0,0,0.65),
      inset 0 1px 1.5px rgba(255,255,255,0.35),
      inset 0 -2px 4px rgba(0,0,0,0.7),
      inset 0 0 0 2px #14171d;
    outline: none;
  }
  .calc-body.screen-only {
    aspect-ratio: 320 / 240;
    border-radius: 6px;
    background: #111318;
    padding: 0;
  }
  .calc-body.screen-only .brand-row,
  .calc-body.screen-only .dpad-ring,
  .calc-body.screen-only .key-layer {
    display: none;
  }
  .calc-body.screen-only .lcd-bezel {
    left: 0; top: 0; width: 100%; height: 100%;
    border-radius: 6px;
    padding: 0;
  }

  /* Top branding header */
  .brand-row {
    position: absolute;
    left: 6.8%;
    right: 6.8%;
    top: 1.9%;
    height: 4.3%;
    display: flex;
    align-items: center;
    justify-content: space-between;
    pointer-events: none;
  }
  .brand-title {
    display: flex;
    align-items: baseline;
    gap: 5px;
    color: #d6dbe4;
    text-shadow: 0 1px 1px rgba(0,0,0,0.8);
  }
  .brand-title strong { font-size: clamp(9px, 3.1vw, 13px); letter-spacing: 0.3px; color: #f1f5f9; }
  .brand-title span { font-size: clamp(7px, 2.2vw, 9.5px); color: #9aa3b2; }
  .hp-badge {
    width: clamp(16px, 6.2vw, 24px);
    height: clamp(16px, 6.2vw, 24px);
    border-radius: 50%;
    background: linear-gradient(145deg, #f1f5f9, #9aa3b2);
    color: #161920;
    font-weight: 900;
    font-style: italic;
    font-size: clamp(8px, 3vw, 12px);
    display: flex;
    align-items: center;
    justify-content: center;
    box-shadow: 0 1px 2px rgba(0,0,0,0.6), inset 0 1px 0 rgba(255,255,255,0.8);
  }

  /* Recessed LCD glass bezel at (28, 58) size 320x240 in 381x797 */
  .lcd-bezel {
    position: absolute;
    left: 6.3%;
    top: 6.6%;
    width: 86.2%;
    height: 31.6%;
    border-radius: 2.2% / 2.8%;
    background: #0c0e13;
    padding: 1.4%;
    box-shadow:
      inset 0 2px 5px rgba(0,0,0,0.9),
      0 1px 0 rgba(255,255,255,0.16);
  }
  .lcd-wrap {
    position: relative;
    width: 100%;
    height: 100%;
    background: #0b0d12;
    border-radius: 3px;
    overflow: hidden;
    cursor: crosshair;
  }
  #lcd {
    width: 100%;
    height: 100%;
    display: block;
    image-rendering: pixelated;
  }
  .lcd-glass {
    position: absolute;
    inset: 0;
    pointer-events: none;
    background: linear-gradient(135deg, rgba(255,255,255,0.08) 0%, rgba(255,255,255,0) 42%);
    box-shadow: inset 0 0 8px rgba(0,0,0,0.45);
  }

  /* Circular brushed D-pad ring */
  .dpad-ring {
    position: absolute;
    left: 36.2%;
    top: 39.8%;
    width: 26.2%;
    height: 12.6%;
    border-radius: 50%;
    background:
      radial-gradient(circle at 38% 32%, #4a5260 0%, #242932 58%, #15181e 100%);
    box-shadow:
      0 3px 6px rgba(0,0,0,0.7),
      inset 0 1px 1.5px rgba(255,255,255,0.22),
      inset 0 -2px 4px rgba(0,0,0,0.8);
    pointer-events: none;
  }
  .dpad-ring::after {
    content: "";
    position: absolute;
    left: 33%;
    top: 33%;
    width: 34%;
    height: 34%;
    border-radius: 50%;
    background: radial-gradient(circle at 40% 35%, #2b303a, #171a21);
    box-shadow: inset 0 1px 2px rgba(0,0,0,0.8);
  }

  /* Key layer */
  .key-layer {
    position: absolute;
    inset: 0;
  }
  .hp-key {
    position: absolute;
    border: none;
    padding: 0;
    margin: 0;
    border-radius: 4px;
    cursor: pointer;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    line-height: 1;
    transition: transform 40ms ease, box-shadow 40ms ease, filter 60ms ease;
    color: #f3f4f6;
    font-family: inherit;
    overflow: visible;
  }
  .hp-key:hover { filter: brightness(1.14); }
  .hp-key.pressed, .hp-key:active {
    transform: translateY(1.5px);
    box-shadow: 0 1px 1px rgba(0,0,0,0.8), inset 0 1px 2px rgba(0,0,0,0.5) !important;
  }

  .k-dark, .k-top, .k-sci, .k-op, .k-on {
    background: linear-gradient(180deg, #323742 0%, #1d2027 100%);
    box-shadow:
      0 2.5px 3px rgba(0,0,0,0.75),
      inset 0 1px 0.5px rgba(255,255,255,0.22),
      inset 0 -1px 1px rgba(0,0,0,0.6);
  }
  .k-num {
    background: linear-gradient(180deg, #4b5261 0%, #2d323c 100%);
    box-shadow:
      0 2.5px 3px rgba(0,0,0,0.75),
      inset 0 1px 0.5px rgba(255,255,255,0.28),
      inset 0 -1px 1px rgba(0,0,0,0.55);
  }
  .k-enter {
    background: linear-gradient(180deg, #3a404c 0%, #21252d 100%);
    box-shadow:
      0 2.5px 3px rgba(0,0,0,0.75),
      inset 0 1px 0.5px rgba(255,255,255,0.25),
      inset 0 -1px 1px rgba(0,0,0,0.6);
  }
  .k-shift {
    background: linear-gradient(180deg, #2d8ad4 0%, #185e96 100%);
    box-shadow:
      0 2.5px 3px rgba(0,0,0,0.75),
      inset 0 1px 0.5px rgba(255,255,255,0.35),
      inset 0 -1px 1px rgba(0,0,0,0.5);
  }
  .k-alpha {
    background: linear-gradient(180deg, #df6e22 0%, #a3460e 100%);
    box-shadow:
      0 2.5px 3px rgba(0,0,0,0.75),
      inset 0 1px 0.5px rgba(255,255,255,0.35),
      inset 0 -1px 1px rgba(0,0,0,0.5);
  }
  .k-dpad {
    background: transparent !important;
    box-shadow: none !important;
    color: #cbd5e1;
    font-size: clamp(7px, 2.4vw, 10px);
  }
  .k-dpad:hover { color: #ffffff; }

  .k-main {
    font-size: clamp(7px, 2.5vw, 11px);
    font-weight: 700;
    letter-spacing: -0.2px;
    text-shadow: 0 1px 1px rgba(0,0,0,0.75);
  }
  .k-num .k-main { font-size: clamp(9px, 3.2vw, 14px); }
  .k-sec {
    position: absolute;
    top: 2px;
    left: 3px;
    font-size: clamp(5px, 1.65vw, 7.2px);
    font-weight: 600;
    color: #60b8ff;
    pointer-events: none;
    white-space: nowrap;
  }
  .k-alp {
    position: absolute;
    bottom: 2px;
    right: 3px;
    font-size: clamp(5px, 1.65vw, 7.2px);
    font-weight: 700;
    color: #fb923c;
    pointer-events: none;
  }

  /* Interactive Dialog Overlay inside the LCD */
  .dialog-overlay {
    position: absolute;
    inset: 4px;
    background: rgba(15, 23, 42, 0.94);
    border: 1px solid #3b82f6;
    border-radius: 4px;
    padding: 8px;
    display: none;
    flex-direction: column;
    gap: 6px;
    z-index: 20;
    overflow-y: auto;
    color: #f8fafc;
    font-size: 11px;
  }
  .dialog-overlay.open { display: flex; }
  .dialog-title { font-weight: 700; color: #93c5fd; border-bottom: 1px solid rgba(255,255,255,0.12); padding-bottom: 3px; }
  .dialog-text { white-space: pre-wrap; word-break: break-word; }
  .dialog-field { display: flex; flex-direction: column; gap: 2px; }
  .dialog-field input {
    background: #1e293b;
    color: #fff;
    border: 1px solid #475569;
    border-radius: 3px;
    padding: 3px 5px;
    font-size: 11px;
  }
  .dialog-choices { display: flex; flex-direction: column; gap: 3px; }
  .dialog-choice-btn {
    text-align: left;
    background: #1e293b;
    color: #f1f5f9;
    border: 1px solid #334155;
    border-radius: 3px;
    padding: 4px 6px;
    cursor: pointer;
    font-size: 11px;
  }
  .dialog-choice-btn:hover { background: #2563eb; border-color: #60a5fa; }
  .dialog-actions { display: flex; justify-content: flex-end; gap: 6px; margin-top: auto; }
</style>
</head>
<body>
  <div class="toolbar">
    <button class="tb-btn primary" id="btnRun" title="Run active PPL file without breakpoints">▶ Run</button>
    <button class="tb-btn" id="btnDebug" title="Debug active PPL file with breakpoints (F5)">🐞 Debug</button>
    <button class="tb-btn" id="btnSend" title="Send active PPL file to physical HP Prime (creates or replaces with backup)">⬆ Send</button>
    <button class="tb-btn danger" id="btnStop" title="Stop running or debugging">■ Stop</button>
    <button class="tb-btn" id="btnMode" title="Toggle full calculator skin vs compact screen">Skin</button>
  </div>
  <div class="status-bar" id="statusBar">Ready — click ▶ Run to launch active PPL file</div>
  <div class="stage">
    <div class="calc-body" id="calcBody" tabindex="0">
      <div class="brand-row">
        <div class="brand-title">
          <strong>HP Prime</strong>
          <span>Graphing Calculator</span>
        </div>
        <div class="hp-badge">hp</div>
      </div>
      <div class="lcd-bezel">
        <div class="lcd-wrap" id="lcdWrap">
          <canvas id="lcd" width="320" height="240"></canvas>
          <div class="lcd-glass"></div>
          <div class="dialog-overlay" id="dialogOverlay"></div>
        </div>
      </div>
      <div class="dpad-ring"></div>
      <div class="key-layer" id="keyLayer"></div>
    </div>
  </div>

<script>
  const vscode = acquireVsCodeApi();
  const KEYS = ${keysJson};
  const REF_W = 381;
  const REF_H = 797;

  const calcBody = document.getElementById('calcBody');
  const keyLayer = document.getElementById('keyLayer');
  const lcd = document.getElementById('lcd');
  const ctx = lcd.getContext('2d');
  const lcdWrap = document.getElementById('lcdWrap');
  const statusBar = document.getElementById('statusBar');
  const dialogOverlay = document.getElementById('dialogOverlay');

  // Initial idle screen
  function drawIdleScreen() {
    ctx.fillStyle = '#0f172a';
    ctx.fillRect(0, 0, 320, 240);
    ctx.fillStyle = '#1e293b';
    ctx.fillRect(0, 0, 320, 24);
    ctx.fillStyle = '#93c5fd';
    ctx.font = 'bold 12px sans-serif';
    ctx.fillText('HP Prime PPL — Ready', 10, 16);
    ctx.fillStyle = '#94a3b8';
    ctx.font = '12px sans-serif';
    ctx.fillText('Open a .hpprgm / .ppl file and click', 14, 108);
    ctx.fillStyle = '#e2e8f0';
    ctx.fillText('▶ Run  (or press Alt+Shift+E)', 14, 128);
  }
  drawIdleScreen();

  // Build all 51 proportioned HP Prime keys
  const keyButtons = new Map();
  for (const k of KEYS) {
    const btn = document.createElement('button');
    btn.className = 'hp-key ' + k.cls;
    btn.style.left = (k.bounds[0] / REF_W * 100).toFixed(3) + '%';
    btn.style.top = (k.bounds[1] / REF_H * 100).toFixed(3) + '%';
    btn.style.width = ((k.bounds[2] - k.bounds[0]) / REF_W * 100).toFixed(3) + '%';
    btn.style.height = ((k.bounds[3] - k.bounds[1]) / REF_H * 100).toFixed(3) + '%';
    btn.title = k.label + (k.secondary ? ' / ' + k.secondary : '') + ' (key ' + k.code + ')';

    if (k.secondary) {
      const sec = document.createElement('span');
      sec.className = 'k-sec';
      sec.textContent = k.secondary;
      btn.appendChild(sec);
    }
    const main = document.createElement('span');
    main.className = 'k-main';
    main.textContent = k.label;
    btn.appendChild(main);
    if (k.alpha) {
      const alp = document.createElement('span');
      alp.className = 'k-alp';
      alp.textContent = k.alpha;
      btn.appendChild(alp);
    }

    const press = (e) => {
      e.preventDefault();
      calcBody.focus();
      btn.classList.add('pressed');
      vscode.postMessage({ type: 'key', code: k.code, down: true });
    };
    const release = () => {
      if (btn.classList.contains('pressed')) {
        btn.classList.remove('pressed');
        vscode.postMessage({ type: 'key', code: k.code, down: false });
      }
    };
    btn.addEventListener('pointerdown', press);
    btn.addEventListener('pointerup', release);
    btn.addEventListener('pointerleave', release);
    btn.addEventListener('pointercancel', release);

    keyLayer.appendChild(btn);
    keyButtons.set(k.code, btn);
  }

  // Touch / mouse forwarding on the 320x240 LCD
  let lcdPointerDown = false;
  function lcdCoords(e) {
    const r = lcd.getBoundingClientRect();
    const x = Math.max(0, Math.min(319, Math.floor(((e.clientX - r.left) / r.width) * 320)));
    const y = Math.max(0, Math.min(239, Math.floor(((e.clientY - r.top) / r.height) * 240)));
    return { x, y };
  }
  lcd.addEventListener('pointerdown', (e) => {
    calcBody.focus();
    lcdPointerDown = true;
    lcd.setPointerCapture(e.pointerId);
    const { x, y } = lcdCoords(e);
    vscode.postMessage({ type: 'touch', x, y, down: true });
  });
  lcd.addEventListener('pointermove', (e) => {
    if (!lcdPointerDown) return;
    const { x, y } = lcdCoords(e);
    vscode.postMessage({ type: 'touch', x, y, down: true });
  });
  const endTouch = (e) => {
    if (!lcdPointerDown) return;
    lcdPointerDown = false;
    const { x, y } = lcdCoords(e);
    vscode.postMessage({ type: 'touch', x, y, down: false });
  };
  lcd.addEventListener('pointerup', endTouch);
  lcd.addEventListener('pointercancel', endTouch);

  // PC keyboard forwarding when calculator panel is focused
  const PC_KEY_MAP = {
    ArrowUp: 2, ArrowLeft: 7, ArrowRight: 8, ArrowDown: 12,
    Escape: 4, Enter: 30, Backspace: 19, ' ': 49,
    '0': 47, '1': 42, '2': 43, '3': 44, '4': 37,
    '5': 38, '6': 39, '7': 32, '8': 33, '9': 34,
    '.': 48, '+': 50, '-': 45, '*': 40, '/': 35, ',': 29,
  };
  calcBody.addEventListener('keydown', (e) => {
    if (dialogOverlay.classList.contains('open')) return;
    const code = PC_KEY_MAP[e.key];
    if (code !== undefined) {
      e.preventDefault();
      const btn = keyButtons.get(code);
      if (btn) btn.classList.add('pressed');
      vscode.postMessage({ type: 'key', code, down: true });
    }
  });
  calcBody.addEventListener('keyup', (e) => {
    if (dialogOverlay.classList.contains('open')) return;
    const code = PC_KEY_MAP[e.key];
    if (code !== undefined) {
      e.preventDefault();
      const btn = keyButtons.get(code);
      if (btn) btn.classList.remove('pressed');
      vscode.postMessage({ type: 'key', code, down: false });
    }
  });

  // Toolbar controls
  document.getElementById('btnRun').addEventListener('click', () => {
    closeDialog();
    vscode.postMessage({ type: 'runActive' });
  });
  document.getElementById('btnDebug').addEventListener('click', () => {
    closeDialog();
    vscode.postMessage({ type: 'debugActive' });
  });
  document.getElementById('btnSend').addEventListener('click', () => {
    vscode.postMessage({ type: 'sendActive' });
  });
  document.getElementById('btnStop').addEventListener('click', () => {
    closeDialog();
    vscode.postMessage({ type: 'stop' });
  });
  document.getElementById('btnMode').addEventListener('click', (e) => {
    const screenOnly = calcBody.classList.toggle('screen-only');
    e.target.textContent = screenOnly ? 'LCD' : 'Skin';
  });

  function setStatus(text, cls) {
    statusBar.textContent = text;
    statusBar.className = 'status-bar' + (cls ? ' ' + cls : '');
  }

  function closeDialog() {
    dialogOverlay.classList.remove('open');
    dialogOverlay.innerHTML = '';
  }

  function showDialog(ev) {
    dialogOverlay.innerHTML = '';
    dialogOverlay.classList.add('open');

    if (ev.kind === 'message' || ev.kind === 'message_choice') {
      const t = document.createElement('div');
      t.className = 'dialog-title';
      t.textContent = 'Message';
      const body = document.createElement('div');
      body.className = 'dialog-text';
      body.textContent = ev.text || '';
      const actions = document.createElement('div');
      actions.className = 'dialog-actions';
      if (ev.kind === 'message_choice' && ev.ok_cancel) {
        const cancel = document.createElement('button');
        cancel.className = 'tb-btn';
        cancel.textContent = 'Cancel';
        cancel.onclick = () => { closeDialog(); vscode.postMessage({ type: 'dialog_reply', cancelled: true }); };
        actions.appendChild(cancel);
      }
      const ok = document.createElement('button');
      ok.className = 'tb-btn primary';
      ok.textContent = 'OK';
      ok.onclick = () => { closeDialog(); vscode.postMessage({ type: 'dialog_reply', cancelled: false }); };
      actions.appendChild(ok);
      dialogOverlay.append(t, body, actions);
      ok.focus();
    } else if (ev.kind === 'choose') {
      const t = document.createElement('div');
      t.className = 'dialog-title';
      t.textContent = ev.title || 'Choose';
      const list = document.createElement('div');
      list.className = 'dialog-choices';
      (ev.items || []).forEach((item, idx) => {
        const b = document.createElement('button');
        b.className = 'dialog-choice-btn';
        b.textContent = (idx + 1) + '. ' + item;
        b.onclick = () => {
          closeDialog();
          vscode.postMessage({ type: 'dialog_reply', cancelled: false, choice: idx + 1 });
        };
        list.appendChild(b);
      });
      const actions = document.createElement('div');
      actions.className = 'dialog-actions';
      const cancel = document.createElement('button');
      cancel.className = 'tb-btn';
      cancel.textContent = 'Cancel';
      cancel.onclick = () => { closeDialog(); vscode.postMessage({ type: 'dialog_reply', cancelled: true }); };
      actions.appendChild(cancel);
      dialogOverlay.append(t, list, actions);
    } else if (ev.kind === 'input') {
      const t = document.createElement('div');
      t.className = 'dialog-title';
      t.textContent = ev.title || 'Input';
      dialogOverlay.appendChild(t);
      if (ev.error) {
        const err = document.createElement('div');
        err.style.color = '#f87171';
        err.textContent = ev.error;
        dialogOverlay.appendChild(err);
      }
      const inputs = [];
      (ev.fields || []).forEach((f) => {
        const wrap = document.createElement('div');
        wrap.className = 'dialog-field';
        const lbl = document.createElement('label');
        lbl.textContent = f.label || '';
        const inp = document.createElement('input');
        inp.value = f.current || '';
        inp.placeholder = f.help || '';
        wrap.append(lbl, inp);
        dialogOverlay.appendChild(wrap);
        inputs.push(inp);
      });
      const actions = document.createElement('div');
      actions.className = 'dialog-actions';
      const cancel = document.createElement('button');
      cancel.className = 'tb-btn';
      cancel.textContent = 'Cancel';
      cancel.onclick = () => { closeDialog(); vscode.postMessage({ type: 'dialog_reply', cancelled: true }); };
      const ok = document.createElement('button');
      ok.className = 'tb-btn primary';
      ok.textContent = 'OK';
      ok.onclick = () => {
        const values = inputs.map((i) => i.value);
        closeDialog();
        vscode.postMessage({ type: 'dialog_reply', cancelled: false, values });
      };
      actions.append(cancel, ok);
      dialogOverlay.appendChild(actions);
      if (inputs[0]) inputs[0].focus();
    }
  }

  // Incoming frames & status from ppl serve
  const frameImg = new Image();
  frameImg.onload = () => {
    ctx.drawImage(frameImg, 0, 0, 320, 240);
  };

  window.addEventListener('message', (event) => {
    const ev = event.data;
    if (!ev || typeof ev !== 'object') return;
    switch (ev.type) {
      case 'frame':
        if (ev.png) {
          frameImg.src = 'data:image/png;base64,' + ev.png;
        }
        break;
      case 'started':
        closeDialog();
        setStatus('Running ' + ev.entry + '() [' + ev.program + ']', 'running');
        break;
      case 'status':
        setStatus(ev.text || '', ev.running ? 'running' : '');
        break;
      case 'dialog':
        showDialog(ev);
        break;
      case 'finished':
        closeDialog();
        if (ev.status === 'ok') {
          setStatus('Done — returned: ' + (ev.value !== undefined ? ev.value : '(none)'), '');
        } else if (ev.status === 'cancelled') {
          setStatus('Stopped', '');
        } else {
          setStatus('Error: ' + (ev.error || 'Runtime error'), 'error');
        }
        break;
      default:
        break;
    }
  });
</script>
</body>
</html>`;
  }
}

module.exports = { CalculatorPanelProvider };
