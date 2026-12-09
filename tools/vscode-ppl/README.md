# HP Prime PPL — VS Code Extension (Phase 2)

A zero-dependency VS Code extension that pairs VS Code (and AI coding assistants) with the `hp-prime-emulator` backend (`ppl lsp`, `ppl dap`, `ppl run`, `ppl check`, `ppl device`) and its standalone interactive emulator window (`ppl gui` / `ppl calc`).

## Features

- **Built-in Language Server (`ppl lsp`)**:
  - Live diagnostics in the **Problems** panel as you type (powered directly by `ppl-syntax` + `ppl-compiler`).
  - Autocomplete for user functions, globals, locals, PPL keywords, built-in commands, and HP Prime User Guide catalog commands.
  - Hover documentation showing function signatures, arities, categories, and emulator implementation status.
  - Document Outline (`Ctrl+Shift+O`) and Go-to-Definition (`F12`) for user functions.
  - Compiler-backed semantic highlighting.
- **Native VS Code Debugging (`ppl dap`)**:
  - Set gutter breakpoints in `.hpprgm` / `.ppl` files and press **`F5`** (no `launch.json` required, or customize via `type: "hp-prime-ppl"`).
  - By default (`"panel": true`), debugging streams the live 320×240 screen and routes keypad/touch/dialog input directly through the **docked HP Prime Calculator side panel** — no external window or Alt+Tab needed.
  - Supports Step Over (`F10`), Step Into (`F11`), Step Out (`Shift+F11`), Continue (`F5`), Pause, Call Stack, Locals/Globals Variables view, Watch/Hover variable inspection, and live Debug Console output.
- **Embedded Photorealistic HP Prime Side Panel (`ppl serve`)**:
  - Click the **HP Prime** icon in the Activity Bar (or press **`Alt+Shift+E`**) to run your active PPL file inside an embedded, proportioned `381×797` HP Prime G1 calculator right inside VS Code.
  - Drag the view into the **Secondary Side Bar** (right side) to keep your code and live calculator side-by-side in one window.
  - Supports all 51 clickable keys (with blue Shift and orange Alpha legends + D-pad), LCD touch/mouse (`MOUSE`), PC keyboard forwarding, `MSGBOX`/`INPUT`/`CHOOSE` overlays, and a **Skin / LCD** toggle.
- **Run & Emulator Integration**:
  - **Run in Emulator Window (GUI)** (`Alt+Shift+R`) — launches the standalone 320×240 emulator window directly with no step limit.
  - **Run Headless** (`Alt+Shift+H`) — runs non-interactive `PRINT`/`RETURN` programs via `ppl run --json`.
  - **Open Calculator Window** — launches `ppl calc`.
  - **Debug in Terminal** — opens interactive `ppl debug` in a terminal.
- **Physical HP Prime USB Tools**:
  - Read-only `Detect & Info`, `Capture Screenshot` (opens the PNG in VS Code), `List Programs`, and interactive `Send Program` (runs `ppl device send` in a terminal so you explicitly confirm before any transfer).

## Installing / Trying It Locally

No `npm install` or build step is required.

### Option 1: Launch with `--extensionDevelopmentPath`
```powershell
code --extensionDevelopmentPath="C:\Users\epese\Documents\python\hp-prime-emulator\tools\vscode-ppl" "C:\Users\epese\Documents\python\hp-prime-emulator"
```

### Option 2: Install permanently with a directory junction (auto-updates)
```powershell
New-Item -ItemType Junction -Path "$env:USERPROFILE\.vscode\extensions\hp-prime-ppl-0.2.0" -Target "C:\Users\epese\Documents\python\hp-prime-emulator\tools\vscode-ppl"
```

## Configuration

| Setting | Default | Description |
|---|---|---|
| `hpPrimePpl.executablePath` | `""` | Path to `ppl.exe` / `ppl`. Empty auto-detects workspace / ancestor `target/{release,debug}/ppl.exe` or `ppl` on `PATH`. |
| `hpPrimePpl.enableLsp` | `true` | Enable the `ppl lsp` language server for live diagnostics, completion, hover, outline, definition, and semantic tokens. |
| `hpPrimePpl.checkOnSave` | `true` | Fallback `ppl check --json` on save when LSP is disabled. |
| `hpPrimePpl.checkOnOpen` | `true` | Fallback `ppl check --json` on open when LSP is disabled. |
| `hpPrimePpl.engine` | `"native"` | Backend engine (`native`, `auto`, or `firmware`). Keep `native` on Windows. |
| `hpPrimePpl.angleMode` | `"rad"` | Initial `HAngle` (`rad`, `deg`, `grad`). |
| `hpPrimePpl.guiWindowWidth` / `Height` | `640` / `480` | Window size for `ppl gui`. |
| `hpPrimePpl.calcZoom` | `100` | Zoom percentage for `ppl calc`. |
