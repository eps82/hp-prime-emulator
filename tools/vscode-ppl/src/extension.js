'use strict';

const { spawn } = require('child_process');
const path = require('path');
const vscode = require('vscode');
const {
  resolvePplExecutable,
  execPpl,
  parseJsonReport,
  extractDiagnostics,
  formatRunReport,
  suggestProgramName,
  detectDefaultEntry,
  detectDefaultEntrySignature,
  usesInteractiveOrGraphics,
} = require('./pplRunner');
const { PplLspClient } = require('./lspClient');
const { CalculatorPanelProvider } = require('./calculatorPanel');

/** @type {vscode.DiagnosticCollection} */
let diagnosticCollection;
/** @type {vscode.OutputChannel} */
let outputChannel;
/** @type {vscode.StatusBarItem} */
let statusBarItem;
/** @type {string | undefined} */
let extensionRoot;
/** @type {PplLspClient | null} */
let lspClient = null;
/** @type {CalculatorPanelProvider | null} */
let calcPanelProvider = null;
/** Remember the calculator program name chosen per file path. */
const rememberedProgramNames = new Map();

/**
 * Get extension settings and resolved `ppl` executable path.
 * @param {string} [documentPath]
 */
function getSettings(documentPath) {
  const cfg = vscode.workspace.getConfiguration('hpPrimePpl');
  const roots = (vscode.workspace.workspaceFolders || []).map((f) => f.uri.fsPath);
  const activeDocPath =
    documentPath ||
    (vscode.window.activeTextEditor && vscode.window.activeTextEditor.document.uri.scheme === 'file'
      ? vscode.window.activeTextEditor.document.uri.fsPath
      : undefined);
  const executable = resolvePplExecutable(cfg.get('executablePath', ''), roots, {
    documentPath: activeDocPath,
    extensionPath: extensionRoot,
  });
  return {
    executable,
    workspaceRoot: roots[0] || undefined,
    enableLsp: cfg.get('enableLsp', true),
    checkOnSave: cfg.get('checkOnSave', true),
    checkOnOpen: cfg.get('checkOnOpen', true),
    engine: cfg.get('engine', 'native'),
    angleMode: cfg.get('angleMode', 'rad'),
    guiWindowWidth: cfg.get('guiWindowWidth', 640),
    guiWindowHeight: cfg.get('guiWindowHeight', 480),
    calcZoom: cfg.get('calcZoom', 100),
  };
}

/**
 * Build `--engine <engine>` args when not set to `auto`.
 * @param {string} engine
 * @returns {string[]}
 */
function engineArgs(engine) {
  if (engine === 'native' || engine === 'firmware') {
    return ['--engine', engine];
  }
  return [];
}

/**
 * Convert normalized diagnostics into VS Code Diagnostics for a document.
 * @param {vscode.TextDocument} document
 * @param {ReturnType<typeof extractDiagnostics>} items
 * @returns {vscode.Diagnostic[]}
 */
function toVsCodeDiagnostics(document, items) {
  return items.map((item) => {
    const lineIdx = Math.min(item.line, Math.max(0, document.lineCount - 1));
    const lineText = document.lineAt(lineIdx).text;
    const startCol = Math.min(item.col, lineText.length);
    const endCol = Math.min(startCol + Math.max(1, item.length), Math.max(lineText.length, startCol + 1));
    const range = new vscode.Range(lineIdx, startCol, lineIdx, endCol);

    const severity =
      item.severity === 'warning'
        ? vscode.DiagnosticSeverity.Warning
        : item.severity === 'info'
          ? vscode.DiagnosticSeverity.Information
          : vscode.DiagnosticSeverity.Error;

    const diag = new vscode.Diagnostic(range, item.message, severity);
    diag.source = item.source;
    if (item.code) {
      diag.code = item.code;
    }
    return diag;
  });
}

/**
 * Update the status bar item for the active editor.
 * @param {vscode.TextEditor | undefined} editor
 */
function updateStatusBar(editor) {
  if (!editor || editor.document.languageId !== 'ppl') {
    statusBarItem.hide();
    return;
  }
  const diags = diagnosticCollection.get(editor.document.uri) || [];
  const errors = diags.filter((d) => d.severity === vscode.DiagnosticSeverity.Error).length;
  const warnings = diags.filter((d) => d.severity === vscode.DiagnosticSeverity.Warning).length;

  if (errors > 0) {
    statusBarItem.text = `$(error) PPL: ${errors} error${errors === 1 ? '' : 's'}`;
  } else if (warnings > 0) {
    statusBarItem.text = `$(warning) PPL: ${warnings} warning${warnings === 1 ? '' : 's'}`;
  } else {
    statusBarItem.text = '$(check) PPL: OK';
  }
  statusBarItem.tooltip = 'Click to check current HP Prime PPL program';
  statusBarItem.show();
}

/**
 * Show a helpful error if `ppl` executable is missing, with a one-click browse button.
 * @param {string} executable
 */
async function notifyMissingExecutable(executable) {
  const pick = await vscode.window.showErrorMessage(
    `HP Prime PPL: Could not find executable "${executable}". Build the workspace or set "hpPrimePpl.executablePath" in Settings.`,
    'Locate ppl.exe...'
  );
  if (pick === 'Locate ppl.exe...') {
    const selected = await vscode.window.showOpenDialog({
      canSelectMany: false,
      openLabel: 'Select ppl executable',
      filters: process.platform === 'win32' ? { Executable: ['exe'] } : undefined,
    });
    if (selected && selected[0]) {
      await vscode.workspace
        .getConfiguration('hpPrimePpl')
        .update('executablePath', selected[0].fsPath, vscode.ConfigurationTarget.Global);
      vscode.window.showInformationMessage(
        `HP Prime PPL: Set executable path to ${selected[0].fsPath}`
      );
    }
  }
}

/**
 * Get the active PPL document (saving it first if requested).
 * @param {boolean} saveIfDirty
 * @returns {Promise<vscode.TextDocument | null>}
 */
async function getActivePplDocument(saveIfDirty = true) {
  const editor = vscode.window.activeTextEditor;
  if (!editor) {
    vscode.window.showWarningMessage('HP Prime PPL: No active editor.');
    return null;
  }
  const doc = editor.document;
  if (doc.isUntitled) {
    vscode.window.showWarningMessage('HP Prime PPL: Please save the file first.');
    return null;
  }
  if (saveIfDirty && doc.isDirty) {
    const saved = await doc.save();
    if (!saved) {
      return null;
    }
  }
  return doc;
}

/**
 * Run `ppl check --json` on a document and publish VS Code diagnostics.
 * @param {vscode.TextDocument} document
 * @param {{ showOutput?: boolean }} [opts]
 */
async function checkDocument(document, opts = {}) {
  if (document.isUntitled || document.uri.scheme !== 'file') {
    return;
  }
  const settings = getSettings(document.uri.fsPath);
  const args = ['check', document.uri.fsPath, '--json', ...engineArgs(settings.engine)];
  const res = await execPpl(settings.executable, args, {
    cwd: settings.workspaceRoot || path.dirname(document.uri.fsPath),
  });

  if (res.spawnError) {
    notifyMissingExecutable(settings.executable);
    return;
  }

  const report = parseJsonReport(res.stdout);
  if (!report) {
    outputChannel.appendLine(`[ppl check] Unexpected output (exit ${res.code}):`);
    if (res.stdout) outputChannel.appendLine(res.stdout);
    if (res.stderr) outputChannel.appendLine(res.stderr);
    if (opts.showOutput) outputChannel.show(true);
    return;
  }

  const items = extractDiagnostics(report);
  const vsDiags = toVsCodeDiagnostics(document, items);
  diagnosticCollection.set(document.uri, vsDiags);
  updateStatusBar(vscode.window.activeTextEditor);

  if (opts.showOutput) {
    outputChannel.appendLine(
      `[ppl check] ${path.basename(document.uri.fsPath)}: ${report.status} (${items.length} diagnostic${items.length === 1 ? '' : 's'})`
    );
    for (const d of items) {
      outputChannel.appendLine(
        `  ${d.line + 1}:${d.col + 1} [${d.severity}] ${d.message}`
      );
    }
    outputChannel.show(true);
  }
}

/**
 * Run `ppl run --json` headlessly on the active file.
 * @param {{ promptArgs?: boolean }} [opts]
 */
async function runHeadless(opts = {}) {
  const doc = await getActivePplDocument(true);
  if (!doc) return;

  let entry = '';
  let progArgs = '';
  if (opts.promptArgs) {
    entry =
      (await vscode.window.showInputBox({
        prompt: 'Entrypoint function name (leave empty for default EXPORT)',
        placeHolder: 'MAIN',
      })) || '';
    progArgs =
      (await vscode.window.showInputBox({
        prompt: 'Function arguments in PPL syntax (leave empty for none)',
        placeHolder: '50, {1, 2}',
      })) || '';
  } else {
    const sig = detectDefaultEntrySignature(doc.getText(), doc.uri.fsPath);
    if (sig && sig.params.length > 0) {
      const input = await vscode.window.showInputBox({
        prompt: `Arguments for ${sig.name}(${sig.params.join(', ')}) in PPL syntax`,
        placeHolder: sig.params.map(() => '0').join(', '),
      });
      if (input === undefined) return;
      progArgs = input;
    }
  }

  const settings = getSettings();
  const args = [
    'run',
    doc.uri.fsPath,
    '--json',
    '--angle',
    settings.angleMode,
    ...engineArgs(settings.engine),
  ];
  if (entry.trim()) {
    args.push('--entry', entry.trim());
  }
  if (progArgs.trim()) {
    args.push('--args', progArgs.trim(), '--args-format', 'ppl');
  }

  outputChannel.show(true);
  outputChannel.appendLine(`\n> ${settings.executable} ${args.join(' ')}`);

  const res = await execPpl(settings.executable, args, {
    cwd: settings.workspaceRoot || path.dirname(doc.uri.fsPath),
  });

  if (res.spawnError) {
    notifyMissingExecutable(settings.executable);
    return;
  }

  const report = parseJsonReport(res.stdout);
  if (!report) {
    outputChannel.appendLine(res.stdout || res.stderr || `(exited with code ${res.code})`);
    return;
  }

  const items = extractDiagnostics(report);
  diagnosticCollection.set(doc.uri, toVsCodeDiagnostics(doc, items));
  updateStatusBar(vscode.window.activeTextEditor);
  outputChannel.appendLine(formatRunReport(report));
}

/**
 * Launch the interactive emulator window (`ppl gui <file>`).
 */
async function runInteractive() {
  const doc = await getActivePplDocument(true);
  if (!doc) return;

  const settings = getSettings(doc.uri.fsPath);
  const sig = detectDefaultEntrySignature(doc.getText(), doc.uri.fsPath);
  let progArgs = '';
  if (sig && sig.params.length > 0) {
    const input = await vscode.window.showInputBox({
      prompt: `Arguments for ${sig.name}(${sig.params.join(', ')}) in PPL syntax`,
      placeHolder: sig.params.map(() => '0').join(', '),
    });
    if (input === undefined) return;
    progArgs = input.trim();
  }
  const args = [
    'gui',
    doc.uri.fsPath,
    '--width',
    String(settings.guiWindowWidth),
    '--height',
    String(settings.guiWindowHeight),
    '--angle',
    settings.angleMode,
  ];
  // Passing `--entry` tells `ppl gui` to launch the lightweight standalone
  // 320x240 emulator window directly (with no 1M-step IDE cap) instead of
  // opening the full original desktop IDE.
  if (sig) {
    args.push('--entry', sig.name);
  }
  if (progArgs) {
    args.push('--args', progArgs);
  }
  if (settings.engine === 'native' || settings.engine === 'firmware') {
    args.push('--engine', settings.engine);
  }

  outputChannel.appendLine(`\n[ppl gui] Launching: ${settings.executable} ${args.join(' ')}`);
  const child = spawn(settings.executable, args, {
    cwd: settings.workspaceRoot || path.dirname(doc.uri.fsPath),
    stdio: ['ignore', 'pipe', 'pipe'],
  });

  child.on('error', (err) => {
    if (err.code === 'ENOENT') {
      notifyMissingExecutable(settings.executable);
    } else {
      outputChannel.appendLine(`[ppl gui] Failed to launch: ${err.message}`);
      outputChannel.show(true);
    }
  });
  child.stdout.on('data', (chunk) => outputChannel.append(chunk.toString()));
  child.stderr.on('data', (chunk) => outputChannel.append(chunk.toString()));
  child.on('close', (code) => {
    outputChannel.appendLine(`[ppl gui] Window closed (exit ${code}).`);
  });
}

/**
 * Launch the standalone calculator window (`ppl calc`).
 */
function openCalculator() {
  const settings = getSettings();
  const args = ['calc', '--zoom', String(settings.calcZoom), ...engineArgs(settings.engine)];

  outputChannel.appendLine(`\n[ppl calc] Launching: ${settings.executable} ${args.join(' ')}`);
  const child = spawn(settings.executable, args, {
    cwd: settings.workspaceRoot,
    stdio: ['ignore', 'pipe', 'pipe'],
  });

  child.on('error', (err) => {
    if (err.code === 'ENOENT') {
      notifyMissingExecutable(settings.executable);
    } else {
      outputChannel.appendLine(`[ppl calc] Failed to launch: ${err.message}`);
      outputChannel.show(true);
    }
  });
  child.stderr.on('data', (chunk) => outputChannel.append(chunk.toString()));
}

/**
 * Open an interactive step debugger in VS Code's integrated terminal.
 */
async function debugInTerminal() {
  const doc = await getActivePplDocument(true);
  if (!doc) return;

  const settings = getSettings();
  const terminal = vscode.window.createTerminal({
    name: `PPL Debug: ${path.basename(doc.uri.fsPath)}`,
    cwd: settings.workspaceRoot || path.dirname(doc.uri.fsPath),
    shellPath: settings.executable,
    shellArgs: ['debug', doc.uri.fsPath, '--angle', settings.angleMode],
  });
  terminal.show();
}

/**
 * Run read-only `ppl device detect` and `ppl device info`.
 */
async function deviceDetect() {
  const settings = getSettings();
  outputChannel.show(true);
  outputChannel.appendLine('\n--- HP Prime Device Detect & Info (Read-Only) ---');

  const detectRes = await execPpl(settings.executable, ['device', 'detect'], {
    cwd: settings.workspaceRoot,
  });
  if (detectRes.spawnError) {
    notifyMissingExecutable(settings.executable);
    return;
  }
  if (detectRes.stdout) outputChannel.appendLine(detectRes.stdout.trim());
  if (detectRes.stderr) outputChannel.appendLine(detectRes.stderr.trim());

  const infoRes = await execPpl(settings.executable, ['device', 'info'], {
    cwd: settings.workspaceRoot,
  });
  if (infoRes.stdout) outputChannel.appendLine(infoRes.stdout.trim());
  if (infoRes.stderr) outputChannel.appendLine(infoRes.stderr.trim());
}

/**
 * Capture a read-only screenshot from the connected HP Prime and open it in VS Code.
 */
async function deviceScreenshot() {
  const settings = getSettings();
  const defaultDir = settings.workspaceRoot || require('os').tmpdir();
  const uri = await vscode.window.showSaveDialog({
    defaultUri: vscode.Uri.file(path.join(defaultDir, 'hp-prime-screen.png')),
    filters: { 'PNG Image': ['png'] },
    saveLabel: 'Save Calculator Screenshot',
  });
  if (!uri) return;

  outputChannel.show(true);
  outputChannel.appendLine(`\n[ppl device] Capturing screenshot to ${uri.fsPath}...`);

  const res = await execPpl(
    settings.executable,
    ['device', 'screenshot', uri.fsPath],
    { cwd: settings.workspaceRoot }
  );
  if (res.spawnError) {
    notifyMissingExecutable(settings.executable);
    return;
  }
  if (res.stdout) outputChannel.appendLine(res.stdout.trim());
  if (res.stderr) outputChannel.appendLine(res.stderr.trim());

  if (res.code === 0) {
    await vscode.commands.executeCommand('vscode.open', uri);
  } else {
    vscode.window.showErrorMessage(
      `HP Prime Device: Screenshot failed (exit ${res.code}). See "HP Prime PPL" output.`
    );
  }
}

/**
 * List programs on the connected HP Prime (read-only).
 */
async function devicePrograms() {
  const settings = getSettings();
  outputChannel.show(true);
  outputChannel.appendLine('\n--- HP Prime Device Programs (Read-Only) ---');

  const res = await execPpl(settings.executable, ['device', 'programs', 'list'], {
    cwd: settings.workspaceRoot,
  });
  if (res.spawnError) {
    notifyMissingExecutable(settings.executable);
    return;
  }
  if (res.stdout) outputChannel.appendLine(res.stdout.trim());
  if (res.stderr) outputChannel.appendLine(res.stderr.trim());
}

/**
 * Send the active PPL program to the physical HP Prime over USB:
 *  - If the program already exists on the calculator: prepares a backed-up
 *    replacement (`ppl device --json replace prepare`), asks the user for
 *    explicit confirmation bound to the exact source, and runs
 *    `ppl device --json replace apply --operation-id <id> --yes`.
 *  - If the program does not exist yet: launches `ppl device send <NAME> <FILE>`
 *    in an interactive VS Code terminal so the user confirms creation.
 */
async function deviceSend() {
  const doc = await getActivePplDocument(true);
  if (!doc) return;

  const frozenText = doc.getText();
  const suggested =
    rememberedProgramNames.get(doc.uri.fsPath) || suggestProgramName(doc.uri.fsPath);
  const nameInput = await vscode.window.showInputBox({
    prompt:
      'Target program name on HP Prime (1-16 chars [A-Za-z0-9_], starts with a letter)',
    value: suggested,
    validateInput: (val) => {
      if (!/^[A-Za-z][A-Za-z0-9_]{0,15}$/.test(val.trim())) {
        return 'Must be 1-16 characters of [A-Za-z0-9_] starting with a letter.';
      }
      return null;
    },
  });
  if (!nameInput) return;

  const targetName = nameInput.trim();
  rememberedProgramNames.set(doc.uri.fsPath, targetName);

  const settings = getSettings(doc.uri.fsPath);
  const cwd = settings.workspaceRoot || path.dirname(doc.uri.fsPath);

  outputChannel.show(true);
  outputChannel.appendLine(
    `\n--- HP Prime Send: ${targetName} (${path.basename(doc.uri.fsPath)}) ---`
  );

  // Step 1: Prepare replacement (100% read-only on the calculator; backs up if present).
  const prepRes = await vscode.window.withProgress(
    {
      location: vscode.ProgressLocation.Notification,
      title: `HP Prime: Checking "${targetName}" on calculator...`,
      cancellable: false,
    },
    () =>
      execPpl(
        settings.executable,
        ['device', '--json', 'replace', 'prepare', targetName, doc.uri.fsPath],
        { cwd, timeoutMs: 120000 }
      )
  );

  if (prepRes.spawnError) {
    notifyMissingExecutable(settings.executable);
    return;
  }

  const prepJson = parseJsonReport(prepRes.stdout);

  // Case A: Program already exists and was backed up cleanly -> confirm & replace.
  if (prepRes.code === 0 && prepJson && prepJson.operation_id) {
    if (doc.isDirty || doc.getText() !== frozenText) {
      vscode.window.showWarningMessage(
        `HP Prime: "${path.basename(doc.uri.fsPath)}" was edited while preparing replacement. Save and retry.`
      );
      return;
    }

    const opId = prepJson.operation_id;
    const sizeInfo =
      prepJson.sizes && typeof prepJson.sizes.utf16_bytes === 'number'
        ? `${prepJson.sizes.utf16_bytes} UTF-16 bytes`
        : 'ready';
    outputChannel.appendLine(
      `Prepared backed-up replacement: operation=${opId}, size=${sizeInfo}, new_sha256=${prepJson.new_sha256 || ''}`
    );

    const choice = await vscode.window.showWarningMessage(
      `Program "${targetName}" already exists on the HP Prime.\n\nA raw backup was saved locally (operation ${opId}). Replace it with the current file (${sizeInfo})?`,
      { modal: true },
      'Replace'
    );
    if (choice !== 'Replace') {
      outputChannel.appendLine('Replacement cancelled by user (backup preserved in artifacts/delete).');
      return;
    }

    if (doc.isDirty || doc.getText() !== frozenText) {
      vscode.window.showWarningMessage(
        `HP Prime: "${path.basename(doc.uri.fsPath)}" changed before applying replacement. Cancelled.`
      );
      return;
    }

    const applyRes = await vscode.window.withProgress(
      {
        location: vscode.ProgressLocation.Notification,
        title: `HP Prime: Replacing "${targetName}" on calculator...`,
        cancellable: false,
      },
      () =>
        execPpl(
          settings.executable,
          ['device', '--json', 'replace', 'apply', '--operation-id', opId, '--yes'],
          { cwd, timeoutMs: 120000 }
        )
    );

    if (applyRes.stdout) outputChannel.appendLine(applyRes.stdout.trim());
    if (applyRes.stderr) outputChannel.appendLine(applyRes.stderr.trim());

    if (applyRes.code === 0) {
      vscode.window.showInformationMessage(
        `HP Prime: Replaced "${targetName}" on calculator (verified by readback).`
      );
    } else {
      const applyJson = parseJsonReport(applyRes.stdout);
      const errMsg =
        (applyJson && applyJson.error) || applyRes.stderr.trim() || `exit ${applyRes.code}`;
      vscode.window.showErrorMessage(
        `HP Prime: Replace failed for "${targetName}" (operation ${opId}): ${errMsg}`
      );
    }
    return;
  }

  // Case B: Program does not exist yet on the calculator -> create new cleanly via `ppl_programs::create_new`.
  const errText =
    (prepJson && typeof prepJson.error === 'string' ? prepJson.error : '') ||
    prepRes.stderr ||
    prepRes.stdout ||
    '';
  if (/not present on this calculator|absent/i.test(errText)) {
    if (doc.isDirty || doc.getText() !== frozenText) {
      vscode.window.showWarningMessage(
        `HP Prime: "${path.basename(doc.uri.fsPath)}" was edited before upload. Save and retry.`
      );
      return;
    }

    outputChannel.appendLine(
      `"${targetName}" is not on the calculator yet. Creating new program via \`ppl device replace create\`...`
    );

    const createRes = await vscode.window.withProgress(
      {
        location: vscode.ProgressLocation.Notification,
        title: `HP Prime: Sending new program "${targetName}" to calculator...`,
        cancellable: false,
      },
      () =>
        execPpl(
          settings.executable,
          ['device', '--json', 'replace', 'create', targetName, doc.uri.fsPath, '--yes'],
          { cwd, timeoutMs: 120000 }
        )
    );

    if (createRes.stdout) outputChannel.appendLine(createRes.stdout.trim());
    if (createRes.stderr) outputChannel.appendLine(createRes.stderr.trim());

    if (createRes.code === 0) {
      vscode.window.showInformationMessage(
        `HP Prime: Sent new program "${targetName}" to calculator (verified by readback).`
      );
    } else {
      const createJson = parseJsonReport(createRes.stdout);
      const createErr =
        (createJson && createJson.error) || createRes.stderr.trim() || `exit ${createRes.code}`;
      vscode.window.showErrorMessage(
        `HP Prime: Failed to send "${targetName}": ${createErr}`
      );
    }
    return;
  }

  // Case C: Real error (not connected, busy, compile error, unverified firmware).
  outputChannel.appendLine(`Send aborted: ${errText.trim() || `exit ${prepRes.code}`}`);
  vscode.window.showErrorMessage(
    `HP Prime: Could not send "${targetName}": ${errText.trim() || `exit ${prepRes.code}`}`
  );
}

/**
 * @param {vscode.ExtensionContext} context
 */
function activate(context) {
  extensionRoot = context.extensionPath;
  diagnosticCollection = vscode.languages.createDiagnosticCollection('hp-prime-ppl');
  outputChannel = vscode.window.createOutputChannel('HP Prime PPL');
  statusBarItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 100);
  statusBarItem.command = 'hpPrimePpl.checkFile';

  // Native VS Code Debug Adapter Protocol (DAP) via `ppl dap`
  const dapFactory = vscode.debug.registerDebugAdapterDescriptorFactory('hp-prime-ppl', {
    createDebugAdapterDescriptor: (session) => {
      const programPath = session.configuration && session.configuration.program;
      const settings = getSettings(programPath);
      return new vscode.DebugAdapterExecutable(settings.executable, ['dap']);
    },
  });

  const dapConfigProvider = vscode.debug.registerDebugConfigurationProvider('hp-prime-ppl', {
    resolveDebugConfiguration: async (_folder, config) => {
      const editor = vscode.window.activeTextEditor;
      if (!config.type && !config.request && !config.name) {
        if (editor && editor.document.languageId === 'ppl') {
          config.type = 'hp-prime-ppl';
          config.name = 'Debug Current PPL Program';
          config.request = 'launch';
          config.program = '${file}';
          config.stopOnEntry = false;
        }
      }
      if (!config.angle) {
        config.angle = getSettings().angleMode;
      }
      if (editor && editor.document.languageId === 'ppl') {
        const text = editor.document.getText();
        const sig = detectDefaultEntrySignature(text, editor.document.uri.fsPath);
        if (sig && sig.params.length > 0 && !config.args) {
          const input = await vscode.window.showInputBox({
            prompt: `Arguments for ${sig.name}(${sig.params.join(', ')}) in PPL syntax`,
            placeHolder: sig.params.map(() => '0').join(', '),
          });
          if (input === undefined) {
            return undefined; // user cancelled
          }
          config.args = input;
        }
        if (config.panel === undefined && !config.gui && !config.keys) {
          config.panel = true;
        }
      }
      return config;
    },
  });

  // Built-in LSP client (`ppl lsp`) for live diagnostics, completion, hover, symbols, definition, semantic tokens
  lspClient = new PplLspClient(
    () => getSettings(),
    diagnosticCollection,
    outputChannel,
    () => updateStatusBar(vscode.window.activeTextEditor)
  );
  const lspDisposables = lspClient.registerProviders();
  if (getSettings().enableLsp) {
    lspClient.start();
  }

  // Embedded photorealistic HP Prime calculator side panel (`ppl serve`)
  calcPanelProvider = new CalculatorPanelProvider(
    (docPath) => getSettings(docPath),
    outputChannel,
    notifyMissingExecutable
  );
  const calcViewDisposable = vscode.window.registerWebviewViewProvider(
    'hpPrimePpl.calculatorView',
    calcPanelProvider,
    { webviewOptions: { retainContextWhenHidden: true } }
  );

  // Route custom DAP events (`ppl/frame`, `ppl/dialog`) into the docked calculator panel
  const dapStartListener = vscode.debug.onDidStartDebugSession((session) => {
    if (
      session.type === 'hp-prime-ppl' &&
      session.configuration &&
      session.configuration.panel &&
      calcPanelProvider
    ) {
      calcPanelProvider.attachDebugSession(session);
    }
  });
  const dapEndListener = vscode.debug.onDidTerminateDebugSession((session) => {
    if (session.type === 'hp-prime-ppl' && calcPanelProvider) {
      calcPanelProvider.detachDebugSession(session);
    }
  });
  const dapCustomEventListener = vscode.debug.onDidReceiveDebugSessionCustomEvent((e) => {
    if (e.session.type !== 'hp-prime-ppl' || !calcPanelProvider) return;
    if (e.event === 'ppl/frame' && e.body && e.body.png) {
      calcPanelProvider.postEvent({ type: 'frame', png: e.body.png });
    } else if (e.event === 'ppl/dialog' && e.body) {
      calcPanelProvider.postEvent({ type: 'dialog', ...e.body });
    }
  });

  context.subscriptions.push(
    diagnosticCollection,
    outputChannel,
    statusBarItem,
    dapFactory,
    dapConfigProvider,
    dapStartListener,
    dapEndListener,
    dapCustomEventListener,
    calcViewDisposable,
    ...lspDisposables,
    vscode.commands.registerCommand('hpPrimePpl.runInPanel', () => {
      if (calcPanelProvider) {
        calcPanelProvider.runActiveFile();
      }
    }),
    vscode.commands.registerCommand('hpPrimePpl.checkFile', async () => {
      const doc = await getActivePplDocument(true);
      if (doc) await checkDocument(doc, { showOutput: true });
    }),
    vscode.commands.registerCommand('hpPrimePpl.runHeadless', () => runHeadless({ promptArgs: false })),
    vscode.commands.registerCommand('hpPrimePpl.runHeadlessWithArgs', () => runHeadless({ promptArgs: true })),
    vscode.commands.registerCommand('hpPrimePpl.runInteractive', runInteractive),
    vscode.commands.registerCommand('hpPrimePpl.openCalculator', openCalculator),
    vscode.commands.registerCommand('hpPrimePpl.debugInTerminal', debugInTerminal),
    vscode.commands.registerCommand('hpPrimePpl.deviceDetect', deviceDetect),
    vscode.commands.registerCommand('hpPrimePpl.deviceScreenshot', deviceScreenshot),
    vscode.commands.registerCommand('hpPrimePpl.devicePrograms', devicePrograms),
    vscode.commands.registerCommand('hpPrimePpl.deviceSend', deviceSend),
    vscode.workspace.onDidChangeTextDocument((ev) => {
      if (ev.document.languageId === 'ppl' && lspClient && getSettings().enableLsp) {
        lspClient.didChange(ev.document);
      }
    }),
    vscode.workspace.onDidSaveTextDocument((doc) => {
      if (doc.languageId !== 'ppl') return;
      const s = getSettings(doc.uri.fsPath);
      if (lspClient && s.enableLsp && lspClient.ready) {
        lspClient.didSave(doc);
      } else if (s.checkOnSave) {
        checkDocument(doc);
      }
    }),
    vscode.workspace.onDidOpenTextDocument((doc) => {
      if (doc.languageId !== 'ppl') return;
      const s = getSettings(doc.uri.fsPath);
      if (lspClient && s.enableLsp && lspClient.ready) {
        lspClient.didOpen(doc);
      } else if (s.checkOnOpen) {
        checkDocument(doc);
      }
    }),
    vscode.workspace.onDidCloseTextDocument((doc) => {
      if (lspClient && doc.languageId === 'ppl') {
        lspClient.didClose(doc);
      }
      diagnosticCollection.delete(doc.uri);
    }),
    vscode.workspace.onDidChangeConfiguration((ev) => {
      if (
        ev.affectsConfiguration('hpPrimePpl.executablePath') ||
        ev.affectsConfiguration('hpPrimePpl.enableLsp')
      ) {
        if (lspClient) {
          lspClient.stop();
          if (getSettings().enableLsp) {
            lspClient.start();
          }
        }
      }
    }),
    vscode.window.onDidChangeActiveTextEditor((editor) => {
      updateStatusBar(editor);
    })
  );

  // Fallback check on already-open documents if LSP is disabled.
  if (!getSettings().enableLsp && getSettings().checkOnOpen) {
    for (const doc of vscode.workspace.textDocuments) {
      if (doc.languageId === 'ppl') {
        checkDocument(doc);
      }
    }
  }
  updateStatusBar(vscode.window.activeTextEditor);
}

function deactivate() {
  if (calcPanelProvider) {
    calcPanelProvider.stopServer();
    calcPanelProvider = null;
  }
  if (lspClient) {
    lspClient.stop();
    lspClient = null;
  }
  if (diagnosticCollection) {
    diagnosticCollection.clear();
  }
}

module.exports = { activate, deactivate };
