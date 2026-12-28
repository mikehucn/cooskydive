# Changelog

## Unreleased

First public-tree state of the Rust port:

- FAST closed-loop engine (streaming line execution, burst escalation,
  cycle detection, wait-observation) ported from MiniSkydive Python.
- Reflection quality gate with history recall (keyword, time-range,
  turns and seq query forms) and opt-in bash tool loop (default off).
- Speculative partial-speech steps: zero-LLM instant app/site opens,
  one-step LLM speculation on ephemeral probes, live-note injection
  into running tasks, KV prefill warming.
- Platform executors: Windows SendInput (virtual-desktop multi-monitor,
  per-monitor DPI, Unicode typing, UIPI detection), macOS CoreGraphics
  CGEvent via raw FFI, Android via ADB. Linux not yet supported.
- Standalone settings schema mirroring the original `config.toml`
  sections, plus a standalone binary with its own HUD window and a
  stdio MCP sidecar (`computer_screenshot/action/open`).
- Optimizations vs upstream: done-first completion receipts with async
  verification, cancel/error event split, single-frame FAST turns with
  adaptive image tiers, frame archive retention cap, in-process event
  delivery (no file polling).

Known limitations (see README.md): overlay annotations are record-only
(not rendered), macOS capture is single-display via `screencapture`,
the original HTTP/WS daemon surface is not replicated, and there is no
proactive-watch or realtime-voice bridge.
