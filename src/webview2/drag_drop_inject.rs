// Copyright 2020-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Keeping our drop target REGISTERED, not just registering it once.
//!
//! `WebView::new` issues `SetAllowExternalDrop(false)` and then constructs
//! the `DragDropController`, which registers an `IDropTarget` on the
//! WebView2 child window so drags surface as wry events instead of being
//! swallowed by Chromium. The problem is that WebView2 keeps acting on that
//! window asynchronously for hundreds of milliseconds after the controller
//! is handed back:
//!
//! - it can register its OWN drop target after we registered ours
//!   (measured at ~530 ms after process start, well after creation), and
//! - `RevokeDragDrop` is per-window, not per-owner, so when it tears its
//!   registration down it can tear OURS down instead.
//!
//! Any register-once strategy therefore loses whenever WebView2 moves
//! last — measured on Windows 11 at most launches, alternating
//! unpredictably. The failure is quiet: OLE either finds WebView2's target
//! (which refuses, the cursor shows the no-entry sign) or walks up to the
//! top-level window's target (the cursor shows "copy" while the webview
//! never receives a single drag event).
//!
//! So this module makes the registration SUPERVISED for a short window:
//!
//! - every registration also stamps the hwnd with a `WRY_DROP_TARGET`
//!   window property recording the value OLE stored, so "is OUR target the
//!   active one" is a two-`GetProp` comparison (and externally observable,
//!   which is how this was diagnosed);
//! - the host hwnd (which wry owns and WebView2 never touches) is
//!   registered as a walk-up backstop, not just the enumerated children;
//! - a timer subclass on the host re-checks every 250 ms for 4 s —
//!   re-enumerating children, so a WebView2 window that did not exist yet
//!   at construction time is picked up too — and re-registers wherever the
//!   active target is no longer ours. WebView2's own moves land well
//!   inside the first second; the 4 s horizon is margin, after which the
//!   timer and subclass remove themselves.

use std::{ffi::c_void, rc::Rc};

/// DIAGNOSTIC ONLY (this fork, dropped before upstreaming): appends a
/// timestamped line to `%TEMP%\wry-drag.log`. The failure under
/// investigation shows a healthy registration that answers drags with
/// DROPEFFECT_NONE, and only in-process eyes can say which link breaks —
/// registration, dispatch, or the data object.
pub(super) fn dlog(msg: &str) {
  use std::io::Write as _;
  let ms = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_millis())
    .unwrap_or(0);
  let path = std::env::temp_dir().join("wry-drag.log");
  if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
    let _ = writeln!(f, "{ms} {msg}");
  }
}

use windows::{
  core::{w, BOOL, PCWSTR},
  Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::Ole::{IDropTarget, RegisterDragDrop, RevokeDragDrop},
    UI::{
      Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
      WindowsAndMessaging::{
        EnumChildWindows, GetPropW, GetWindowThreadProcessId, KillTimer, RemovePropW, SetPropW,
        SetTimer, WM_DESTROY, WM_TIMER,
      },
    },
  },
};

use super::drag_drop::DragDropTarget;
use crate::DragDropEvent;

/// Window property naming the OLE-stored value of OUR registration. OLE
/// itself stores the active target under `OleDropTargetInterface`; equality
/// of the two props is the "ours is active" test.
const MARKER_PROP: PCWSTR = w!("WRY_DROP_TARGET");
/// The property OLE uses internally for `RegisterDragDrop`. Read-only use.
const OLE_PROP: PCWSTR = w!("OleDropTargetInterface");

const TIMER_ID: usize = 0x5752_5944; // "WRYD"
const TIMER_INTERVAL_MS: u32 = 250;
/// 16 ticks x 250 ms = 4 s of supervision, then the machinery removes
/// itself. WebView2's late moves were measured at ~0.5 s; this is margin.
const TIMER_MAX_TICKS: u32 = 16;
const SUBCLASS_ID: usize = 0x5752_5944;

struct SupervisorState {
  handler: Rc<dyn Fn(DragDropEvent) -> bool>,
  /// Keep-alives for targets registered by the supervisor. OLE holds its
  /// own COM reference, so these exist for tidiness parity with
  /// `DragDropController::drop_targets`, not correctness.
  targets: Vec<IDropTarget>,
  ticks: u32,
}

/// Revoke-then-register OUR target on `hwnd` and stamp the marker.
/// Registration can legitimately fail (a cross-process child — WebView2's
/// renderer windows belong to msedgewebview2.exe); those simply stay
/// unmarked and unsupervised.
pub(super) fn register_marked(
  hwnd: HWND,
  handler: Rc<dyn Fn(DragDropEvent) -> bool>,
) -> Option<IDropTarget> {
  // Only windows of THIS process can carry our registration.
  let mut pid = 0u32;
  unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
  if pid != std::process::id() {
    return None;
  }
  let target: IDropTarget = DragDropTarget::new(hwnd, handler).into();
  unsafe {
    let _ = RevokeDragDrop(hwnd);
    if let Err(e) = RegisterDragDrop(hwnd, &target) {
      dlog(&format!("register FAILED hwnd={:?} err={e:?}", hwnd.0));
      return None;
    }
    dlog(&format!("registered hwnd={:?}", hwnd.0));
    // Record what OLE stored, not our own pointer — the comparison must
    // match whatever representation OLE chose.
    let stored = GetPropW(hwnd, OLE_PROP);
    let _ = SetPropW(hwnd, MARKER_PROP, Some(stored));
  }
  Some(target)
}

/// Is OUR registration the active one on `hwnd`?
fn ours_is_active(hwnd: HWND) -> bool {
  unsafe {
    let active = GetPropW(hwnd, OLE_PROP);
    let marker = GetPropW(hwnd, MARKER_PROP);
    !active.is_invalid() && active == marker
  }
}

/// One supervision pass over the host and every current child: wherever the
/// active target is not ours (revoked, replaced, or a window that did not
/// exist last time), re-register.
fn repair(host: HWND, state: &mut SupervisorState) {
  let handler = state.handler.clone();
  let targets = &mut state.targets;
  let mut repair_one = |hwnd: HWND| {
    if !ours_is_active(hwnd) {
      if let Some(target) = register_marked(hwnd, handler.clone()) {
        targets.push(target);
      }
    }
  };
  repair_one(host);
  enumerate_children(host, &mut repair_one);
}

fn enumerate_children(hwnd: HWND, callback: &mut dyn FnMut(HWND)) {
  unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let callback = unsafe { &mut *(lparam.0 as *mut c_void as *mut &mut dyn FnMut(HWND)) };
    callback(hwnd);
    true.into()
  }
  let mut trait_obj: &mut dyn FnMut(HWND) = callback;
  let lparam = LPARAM(&mut trait_obj as *mut _ as isize);
  let _ = unsafe { EnumChildWindows(Some(hwnd), Some(enum_proc), lparam) };
}

/// Arms the supervisor on the host hwnd: an immediate pass now (host
/// backstop + any children the controller has already created), then the
/// timer for the late ones.
pub(super) fn supervise(host: HWND, handler: Rc<dyn Fn(DragDropEvent) -> bool>) {
  let mut state = Box::new(SupervisorState {
    handler,
    targets: Vec::new(),
    ticks: 0,
  });
  repair(host, &mut state);
  unsafe {
    if SetWindowSubclass(
      host,
      Some(supervisor_proc),
      SUBCLASS_ID,
      Box::into_raw(state) as usize,
    )
    .as_bool()
    {
      SetTimer(Some(host), TIMER_ID, TIMER_INTERVAL_MS, None);
    }
    // Subclass installation failing means no supervision — the immediate
    // pass above still ran, which is strictly better than the old
    // register-once behaviour.
  }
}

unsafe extern "system" fn supervisor_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
  _uidsubclass: usize,
  dwrefdata: usize,
) -> LRESULT {
  match msg {
    WM_TIMER if wparam.0 == TIMER_ID => {
      let state = unsafe { &mut *(dwrefdata as *mut SupervisorState) };
      state.ticks += 1;
      let before = state.targets.len();
      repair(hwnd, state);
      if state.targets.len() != before {
        dlog(&format!("supervisor tick {} re-registered {} target(s)",
          state.ticks, state.targets.len() - before));
      }
      if state.ticks >= TIMER_MAX_TICKS {
        unsafe { teardown(hwnd, dwrefdata) };
      }
      return LRESULT(0);
    }
    WM_DESTROY => unsafe {
      let _ = RemovePropW(hwnd, MARKER_PROP);
      teardown(hwnd, dwrefdata);
    },
    _ => {}
  }
  unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

unsafe fn teardown(hwnd: HWND, dwrefdata: usize) {
  unsafe {
    let _ = KillTimer(Some(hwnd), TIMER_ID);
    let _ = RemoveWindowSubclass(hwnd, Some(supervisor_proc), SUBCLASS_ID);
    // OLE holds its own reference to every registered target; dropping the
    // keep-alives does not unregister anything.
    drop(Box::from_raw(dwrefdata as *mut SupervisorState));
  }
}
