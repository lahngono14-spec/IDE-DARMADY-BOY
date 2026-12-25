# Darmady IDE

A lightweight desktop AI agent / IDE for Windows, built with Rust + Tauri.
No preset providers or settings — everything is added manually.

## Features

- Add any OpenAI-compatible provider manually (name, Base URL, model, API key)
- Multiple provider profiles, switch quickly, delete down to empty
- API keys encrypted at rest with Windows DPAPI
- Agent tool loop with no step limit, Stop button, checkpoint Resume
- Workspace file explorer, terminal/logcat panels, auto-compact context
- Optional web search / page reading tools (configured at build time via
  `DARMADY_SEARCH_URL` / `DARMADY_SEARCH_TOKEN` environment variables;
  empty by default)

## Usage

1. Open Darmady IDE — Settings opens automatically on first run.
2. Click **+ Tambah** and fill in provider name, Base URL, model, API key.
3. Optionally test the connection and pick a model from the list.
4. Choose a workspace folder and save.

## Build

```text
core/       Rust core library (agent loop, tools, settings)
src-tauri/  Tauri shell
ui/         Frontend (single-file HTML)
installer/  NSIS installer script
```

Run core tests:

```bash
cd core && cargo test
```
