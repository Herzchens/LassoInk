# CT430 Gate 0 owner runbook: CAP-01 through CAP-06

This procedure collects owner-local evidence about the actual CT430 and its current Windows/driver profile. It complements the software fixtures; it does not itself pass Gate 0 or qualify a different device, firmware, driver, area, display mapping, or pressure curve.

The currently owner-locked source is Direct WM_POINTER with Windows Ink ON. Public Winit events remain diagnostic comparison data. Wintab is a separate comparison path and never becomes an automatic fallback. Do not use RTS or Raw HID in this runbook.

## 1. Keep the evidence local

Use only an owner-controlled Windows PC with the CT430 connected. Keep every generated `.tsv`, project `.inkj`, report, screenshot, and settings record in an owner-local folder outside Git and CI. Do not put handwriting, raw rows, or driver/configuration exports in a public issue, pull request, or hosted artifact. If a review is needed, first prepare a pseudonymized summary with only the metadata and numeric results listed below; keep raw session evidence local.

Run a separately named session for each test condition. Before the first stroke, record the device, firmware if visible, XPPen driver version, Windows build, DPI scaling, monitor resolution, tablet active area, mapped display, pressure curve, Windows Ink state, capture mode, trial/build ID, pseudonymous session ID, and start time. Record any value that is unavailable as unavailable; do not infer it.

Set Windows Ink in the actual Windows/XPPen controls before launching each trial. The `--windows-ink` flag records the declared state; it does not toggle the driver or operating-system setting.

Example PowerShell setup (replace the values with the actual owner-local settings):

```powershell
$trialDir = Join-Path $env:LOCALAPPDATA 'LassoInk\gate0\cap-01-default-direct-ink-on'
.\lassoink-capture-probe.exe --session-dir $trialDir --capture-mode direct `
  --trial-id cap-01-default-direct-ink-on --tablet-profile default --windows-ink on `
  --driver-version 'OWNER-RECORDED-VERSION' --active-area 'OWNER-RECORDED-AREA' `
  --mapped-display 'OWNER-RECORDED-DISPLAY' --pressure-curve 'OWNER-RECORDED-CURVE' `
  --windows-build 'OWNER-RECORDED-BUILD'
```

`--session-dir` chooses both the default project and diagnostic-session directories. `--capture-mode` and `--windows-ink` are independent declarations. Use one fresh directory per trial so a session cannot overwrite another. After closing the diagnostic window, use `--report PATH` on that trial's local session file to produce its report.

If an authorized CAP-05 reproduction is needed, launch with `--controlled-stall-ms 2000`, wait until the window is running, and press F9 once. The configured duration alone does not cause a startup pause. Keep the stall trigger and test build in the trial metadata.

## 2. Use the accepted baseline and bounded follow-ups

Use the already accepted owner-local Direct WM_POINTER / Windows Ink ON evidence as the baseline. Existing accepted owner-local evidence also covers the Ink OFF/Wintab comparison and CAP-05 controlled-stall observation. This repository contains no raw session data or identifying details. Do not repeat source-competition trials merely to run this procedure again.

Further hardware runs are opt-in follow-ups only when the owner identifies a specific unresolved question in the existing evidence. Select one CAP scenario, one device/profile condition, and one bounded trial. Do not run an automatic matrix, repeated stress loop, or required reconnect/profile-change series. A follow-up must use a fresh local session, preserve the actual device settings, and stop immediately if capture becomes unavailable, incomplete, unstable, or ambiguous. Do not change the owner-locked source based on an isolated comparison.

| Follow-up | Capture mode and state | When to run |
| --- | --- | --- |
| Direct owner-locked path | `--capture-mode direct --windows-ink on` | Only to answer a stated gap in CAP-01 through CAP-04 or to verify a concrete regression against the accepted baseline. |
| Ink-off observation | `--capture-mode direct --windows-ink off` | Existing comparison is accepted; repeat only for a specific unresolved Ink OFF behavior. Mouse events remain diagnostics and never become ink. |
| Wintab comparison | `--capture-mode wintab --windows-ink off` | Existing comparison is accepted; repeat only for a specific unresolved API diagnostic question, not as a fallback or source competition. |
| CAP-05 controlled stall | Owner-triggered F9 once | Existing stall observation is accepted; repeat only to reproduce a stated regression, once, at a bounded duration. |
| CAP-06 reconnect/profile observation | One manually selected transition | Optional only for a specific unresolved transition question; stop at the first uncertain state and start a fresh trial after any owner-approved change. |

If a specific CAP-01 through CAP-06 gap remains, use only the matching scenario below for its single bounded follow-up:

1. **CAP-01, continuous curves:** select one shape or motion pattern relevant to the stated gap (for example, one circle, spiral, diagonal, zig-zag, or slow stroke). Measure ordering, coalescing, rate, jitter, and pressure continuity for that bounded trial.
2. **CAP-02, pressure ramp:** one long stroke with gradually increasing then decreasing pressure. Record distinct values and any frame-locked or quantized pattern.
3. **CAP-03, pen-up and hover:** a few deliberately short strokes and taps, hover movement, lift, and re-entry in one bounded trial. Check down/up pairing and whether strokes join across lifts.
4. **CAP-04, button state:** press and release both pen buttons while hovering, touching, and moving. Record only what the selected path actually exposes; do not infer unsupported button semantics.
5. **CAP-05, UI stall/history recovery:** use the F9 procedure above while continuing the planned movement. Compare returned coalesced history and ordering with the idle trial.
6. **CAP-06, one reconnect/profile transition:** after a safe stop, make only the one owner-selected focus, reconnect, active-area, Ink-state, or profile transition. Start one fresh trial and verify its metadata reflects that transition; do not chain transitions.

Do not press through an unavailable or incomplete capture status to obtain a preferred result. Stop the trial if the required pointer APIs are unavailable, capture reports an incomplete/storage failure, a driver/context transition is uncertain, or a Wintab close failure leaves packet processing active. Preserve the session and any valid project prefix with its honest incomplete status. Never synthesize an Up, relabel an API stream, or claim lossless recovery from a missing native record.

## 3. Return evidence checklist

For every optional follow-up trial, the owner-local evidence package should contain:

- The original diagnostic session dump and, when used, its project journal; keep both local.
- The session/build IDs, timestamps, tablet model and firmware, driver version, Windows build, DPI, monitor resolution, active area, mapped display, pressure curve, Ink state, capture path, and profile.
- The report and observed event count, history sample count, duplicate/drop indicators, timestamp monotonicity, delta-time distribution and p50/p95/p99 intervals, pressure distinct-value count/entropy/plateau pattern, positional jitter if measured, enqueue latency, CPU cost, hover availability, down/up pairing, button-state availability, source/device identity, and reconnect/profile behavior.
- A comparison summary that separates raw histories from derived metrics, identifies each unavailable measurement, and cites the exact trial/build that produced it.
- The owner's decision about whether the tested source meets the criteria below, including any partial or failed CAP cases and the observed API-transition/failure behavior.

Nominal device rates are not a strict pass threshold. A source is only a Gate 0 candidate when the physical evidence preserves order, exposes stable device-appropriate history, shows no frame-locked pressure artifact or synthetic duplicate rows, does not lose meaningful samples against the best available reference under controlled stalls, preserves required pen-up/down and button states, replays deterministically, and keeps latency/CPU comfortably below the recognition/render budget. The comparison report and actual CT430 dumps must be reviewed before hardware Gate 0 passes or the canonical source is changed.
