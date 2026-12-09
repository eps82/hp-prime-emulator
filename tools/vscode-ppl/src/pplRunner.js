'use strict';

const { execFile } = require('child_process');
const fs = require('fs');
const path = require('path');

/**
 * Collect candidate repository roots by walking up from a starting directory.
 *
 * @param {string | undefined} startDir
 * @returns {string[]}
 */
function ancestorDirs(startDir) {
  const dirs = [];
  if (!startDir) {
    return dirs;
  }
  let current = path.resolve(startDir);
  for (let i = 0; i < 6; i++) {
    dirs.push(current);
    const parent = path.dirname(current);
    if (parent === current) {
      break;
    }
    current = parent;
  }
  return dirs;
}

/**
 * Resolve the `ppl` executable path.
 * Priority:
 *  1. Explicit user setting (`configuredPath`)
 *  2. Workspace roots, active document ancestors, and extension repo root:
 *     - `target/release/ppl(.exe)`
 *     - `target/debug/ppl(.exe)`
 *     - `../.cache/prime-emulator-target-compact/{release,debug}/ppl(.exe)`
 *  3. `ppl` on PATH
 *
 * @param {string} configuredPath
 * @param {string[]} workspaceRoots
 * @param {{ documentPath?: string, extensionPath?: string }} [extra]
 * @returns {string}
 */
function resolvePplExecutable(configuredPath, workspaceRoots, extra = {}) {
  const trimmed = (configuredPath || '').trim();
  if (trimmed) {
    return trimmed;
  }

  const exeName = process.platform === 'win32' ? 'ppl.exe' : 'ppl';
  const searchRoots = new Set();

  for (const root of Array.isArray(workspaceRoots) ? workspaceRoots : []) {
    for (const dir of ancestorDirs(root)) {
      searchRoots.add(dir);
    }
  }
  if (extra.documentPath) {
    for (const dir of ancestorDirs(path.dirname(extra.documentPath))) {
      searchRoots.add(dir);
    }
  }
  if (extra.extensionPath) {
    for (const dir of ancestorDirs(extra.extensionPath)) {
      searchRoots.add(dir);
    }
  }

  for (const root of searchRoots) {
    const candidates = [
      path.join(root, 'target', 'release', exeName),
      path.join(root, 'target', 'debug', exeName),
      path.join(root, '..', '.cache', 'prime-emulator-target-compact', 'release', exeName),
      path.join(root, '..', '.cache', 'prime-emulator-target-compact', 'debug', exeName),
    ];
    for (const candidate of candidates) {
      if (fs.existsSync(candidate)) {
        return candidate;
      }
    }
  }

  return exeName;
}

/**
 * Execute `ppl` without a shell (safe against spaces and metacharacters).
 *
 * @param {string} executable
 * @param {string[]} args
 * @param {{ cwd?: string, timeoutMs?: number }} [options]
 * @returns {Promise<{ code: number, stdout: string, stderr: string, spawnError: Error | null }>}
 */
function execPpl(executable, args, options = {}) {
  return new Promise((resolve) => {
    execFile(
      executable,
      args,
      {
        cwd: options.cwd,
        timeout: options.timeoutMs || 60000,
        maxBuffer: 10 * 1024 * 1024,
        windowsHide: true,
      },
      (error, stdout, stderr) => {
        if (error && error.code === 'ENOENT') {
          resolve({
            code: -1,
            stdout: stdout || '',
            stderr: stderr || '',
            spawnError: error,
          });
          return;
        }
        const exitCode =
          error && typeof error.code === 'number' ? error.code : error ? 1 : 0;
        resolve({
          code: exitCode,
          stdout: stdout || '',
          stderr: stderr || '',
          spawnError: null,
        });
      }
    );
  });
}

/**
 * Parse a JSON report emitted by `ppl check --json` or `ppl run --json`.
 *
 * @param {string} stdout
 * @returns {object | null}
 */
function parseJsonReport(stdout) {
  const text = (stdout || '').trim();
  if (!text) {
    return null;
  }
  try {
    return JSON.parse(text);
  } catch {
    const firstBrace = text.indexOf('{');
    const lastBrace = text.lastIndexOf('}');
    if (firstBrace >= 0 && lastBrace > firstBrace) {
      try {
        return JSON.parse(text.slice(firstBrace, lastBrace + 1));
      } catch {
        return null;
      }
    }
    return null;
  }
}

/**
 * Normalize `ppl` JSON report diagnostics & runtime errors into 0-based items.
 *
 * @param {object} report
 * @returns {Array<{ line: number, col: number, length: number, severity: 'error'|'warning'|'info', message: string, code: string|null, source: string }>}
 */
function extractDiagnostics(report) {
  if (!report || typeof report !== 'object') {
    return [];
  }

  const rawItems = [
    ...(Array.isArray(report.diagnostics) ? report.diagnostics : []),
    ...(Array.isArray(report.runtime_errors) ? report.runtime_errors : []),
  ];

  const mapped = rawItems.map((item) => {
    const line = Math.max(0, (typeof item.line === 'number' ? item.line : 1) - 1);
    const col = Math.max(0, (typeof item.column === 'number' ? item.column : 1) - 1);

    let length = 1;
    if (
      item.raw_position &&
      typeof item.raw_position.start_byte === 'number' &&
      typeof item.raw_position.end_byte === 'number' &&
      item.raw_position.end_byte > item.raw_position.start_byte
    ) {
      length = item.raw_position.end_byte - item.raw_position.start_byte;
    }

    const sev = String(item.severity || 'error').toLowerCase();
    const severity =
      sev === 'warning' || sev === 'warn'
        ? 'warning'
        : sev === 'info' || sev === 'hint'
          ? 'info'
          : 'error';

    let message = item.message || 'Unknown PPL error';
    if (item.raw_position && typeof item.raw_position.hint === 'string' && item.raw_position.hint) {
      message = `${message}\nHint: ${item.raw_position.hint}`;
    }

    return {
      line,
      col,
      length,
      severity,
      message,
      code: item.code || null,
      source: item.source || 'ppl',
    };
  });

  if (mapped.length === 0 && report.status !== 'success' && report.error && report.error.message) {
    mapped.push({
      line: 0,
      col: 0,
      length: 1,
      severity: 'error',
      message: `${report.error.phase ? `[${report.error.phase}] ` : ''}${report.error.message}`,
      code: report.error.kind || null,
      source: 'ppl',
    });
  }

  return mapped;
}

/**
 * Format a `ppl run --json` report for the VS Code Output Channel.
 *
 * @param {object} report
 * @returns {string}
 */
function formatRunReport(report) {
  const lines = [];
  const headerParts = [
    `[ppl run] ${report.program || '<program>'}`,
    report.entry ? `entry=${report.entry}()` : null,
    `engine=${report.engine || 'native'}`,
    `status=${report.status}`,
  ].filter(Boolean);
  lines.push(headerParts.join(' | '));

  if (Array.isArray(report.output) && report.output.length > 0) {
    lines.push('--- Output ---');
    for (const ev of report.output) {
      if (typeof ev.text === 'string') {
        lines.push(ev.text);
      } else if (ev.value !== undefined && ev.value !== null) {
        lines.push(JSON.stringify(ev.value));
      }
    }
  }

  const displayReturn =
    report.backend && typeof report.backend.display_return === 'string'
      ? report.backend.display_return
      : report.return_value && report.return_value.value !== undefined
        ? String(report.return_value.value)
        : null;

  if (displayReturn !== null) {
    lines.push(`--- Return ---`);
    lines.push(displayReturn);
  }

  const diags = extractDiagnostics(report);
  if (diags.length > 0) {
    lines.push('--- Diagnostics ---');
    for (const d of diags) {
      const loc = `${d.line + 1}:${d.col + 1}`;
      const code = d.code ? ` (${d.code})` : '';
      lines.push(`[${d.severity.toUpperCase()}] ${loc}${code}: ${d.message}`);
    }
  }

  if (report.backend && report.backend.runtime_kind === 'ScriptExhausted') {
    lines.push(
      'Tip: This program waits for interactive input (GETKEY/WAIT/INPUT). Use "HP Prime PPL: Run in Emulator Window (GUI)" (Alt+Shift+R) to run it interactively.'
    );
  }

  if (report.timings && typeof report.timings.total_s === 'number') {
    const ms = (report.timings.total_s * 1000).toFixed(2);
    lines.push(`Completed in ${ms} ms (exit ${report.exit_code}).`);
  }

  return lines.join('\n');
}

/**
 * Derive a valid HP Prime program name (1-16 chars of [A-Za-z0-9_], starting with a letter).
 *
 * @param {string} filePath
 * @returns {string}
 */
function suggestProgramName(filePath) {
  const base = path.basename(filePath, path.extname(filePath));
  let cleaned = base.replace(/[^A-Za-z0-9_]/g, '');
  if (!/^[A-Za-z]/.test(cleaned)) {
    cleaned = `P${cleaned}`;
  }
  return cleaned.slice(0, 16) || 'PROGRAM';
}

/**
 * Find the default EXPORT function signature `{ name, params }` in a PPL source file.
 *
 * @param {string} sourceText
 * @param {string} filePath
 * @returns {{ name: string, params: string[] } | null}
 */
function detectDefaultEntrySignature(sourceText, filePath) {
  const re = /^\s*EXPORT\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(([^)]*)\)/gim;
  const funcs = [];
  let match;
  while ((match = re.exec(sourceText || '')) !== null) {
    const params = match[2]
      .split(',')
      .map((p) => p.trim())
      .filter(Boolean);
    funcs.push({ name: match[1], params });
  }
  if (funcs.length === 0) {
    return null;
  }
  const stem = path.basename(filePath || '', path.extname(filePath || '')).toLowerCase();
  const exact = funcs.find((f) => f.name.toLowerCase() === stem);
  return exact || funcs[0];
}

/**
 * Find the default EXPORT function name in a PPL source file (preferring one
 * matching the file stem, otherwise the first EXPORT function).
 *
 * @param {string} sourceText
 * @param {string} filePath
 * @returns {string | null}
 */
function detectDefaultEntry(sourceText, filePath) {
  const sig = detectDefaultEntrySignature(sourceText, filePath);
  return sig ? sig.name : null;
}

/**
 * Heuristic: does this PPL source use interactive input or screen graphics?
 * Used to auto-enable the live 320x240 emulator window during F5 debugging.
 *
 * @param {string} sourceText
 * @returns {boolean}
 */
function usesInteractiveOrGraphics(sourceText) {
  return /\b(WAIT|GETKEY|ISKEYDOWN|MOUSE|INPUT|CHOOSE|MSGBOX|FREEZE|RECT_P|LINE_P|ARC_P|PIXON_P|TEXTOUT_P|BLIT_P|FILLPOLY_P|DIMGROB_P)\b/i.test(
    sourceText || ''
  );
}

module.exports = {
  resolvePplExecutable,
  execPpl,
  parseJsonReport,
  extractDiagnostics,
  formatRunReport,
  suggestProgramName,
  detectDefaultEntry,
  detectDefaultEntrySignature,
  usesInteractiveOrGraphics,
};
