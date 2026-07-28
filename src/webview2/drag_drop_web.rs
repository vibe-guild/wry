// Copyright 2020-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! External file drag-and-drop via Chromium, not via OLE interception.
//!
//! The previous implementation called `SetAllowExternalDrop(false)` and then
//! fought for the OLE drop-target registration on WebView2's own child
//! windows (`RegisterDragDrop` on HWNDs this library does not own — an
//! approach no WebView2 documentation supports). It lost unpredictably, in
//! two measured ways on Windows 11:
//!
//! - WebView2 keeps acting on those windows asynchronously after controller
//!   creation, so register-once races it and supervised re-registration
//!   still broke mid-session; and
//! - even with a healthy registration verified live (our `IDropTarget`
//!   active on every relevant HWND), drags from Explorer's real folder
//!   views never invoked it: the classic cross-process OLE dispatch simply
//!   did not arrive (a synthetic classic drag hung inside `DoDragDrop`),
//!   while drags from the WinUI-hosted views (Home / Gallery / Recent) —
//!   which the modern WinRT pipeline delivers in-process — worked every
//!   time. Same app, same registration, different source machinery.
//!
//! So: stop intercepting. `AllowExternalDrop` stays at its default (true),
//! Chromium receives every external drag natively — the same path Electron
//! apps use, reliable on the same machines where the OLE grab is not — and
//! a document-created script reports the DOM drag events to the host. File
//! PATHS, which the DOM deliberately hides, come from WebView2's documented
//! API for exactly this: `postMessageWithAdditionalObjects(msg, files)`
//! surfaces each DOM `File` host-side as `ICoreWebView2File`, which carries
//! the full path.
//!
//! Semantics kept identical on the wire: the handler receives the same
//! `DragDropEvent`s with PHYSICAL positions (the script multiplies CSS
//! coordinates by `devicePixelRatio`). One knowing difference: `Enter`
//! carries no paths — the DOM does not expose them before the drop, and
//! they were the one part of the old events nothing could rely on anyway
//! whenever the OLE grab lost its race.

use std::path::PathBuf;

use webview2_com::{
  take_pwstr,
  Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, ICoreWebView2File, ICoreWebView2WebMessageReceivedEventArgs2,
  },
  WebMessageReceivedEventHandler,
};
use windows::core::{Interface, PWSTR};

use crate::{DragDropEvent, Error};

/// Every wry drag message starts with this; the ipc handler ignores such
/// messages so they never reach the embedder's ipc path.
pub(super) const MESSAGE_PREFIX: &str = "__WRY_DRAG_DROP__:";

/// Installed at document creation for every navigation. Capture-phase on
/// `window`, gated on the drag actually carrying files, so the page's own
/// non-file HTML5 drag-and-drop stays untouched.
///
/// The enter/leave depth counter is the standard trick: those events fire on
/// every element boundary, and only the 0↔1 transitions are the window edge.
pub(super) const INIT_SCRIPT: &str = r#"
(function () {
  if (window.__WRY_DRAG_DROP_INSTALLED__) { return; }
  window.__WRY_DRAG_DROP_INSTALLED__ = true;
  var depth = 0;
  function hasFiles(e) {
    var t = e.dataTransfer && e.dataTransfer.types;
    if (!t) { return false; }
    for (var i = 0; i < t.length; i++) { if (t[i] === 'Files') { return true; } }
    return false;
  }
  function post(kind, e) {
    var s = window.devicePixelRatio || 1;
    var msg = '__WRY_DRAG_DROP__:' + kind + ':' +
      Math.round(e.clientX * s) + ':' + Math.round(e.clientY * s);
    if (kind === 'drop' && window.chrome.webview.postMessageWithAdditionalObjects) {
      window.chrome.webview.postMessageWithAdditionalObjects(
        msg, Array.prototype.slice.call(e.dataTransfer.files));
    } else {
      window.chrome.webview.postMessage(msg);
    }
  }
  window.addEventListener('dragenter', function (e) {
    if (!hasFiles(e)) { return; }
    e.preventDefault();
    depth++;
    if (depth === 1) { post('enter', e); }
  }, true);
  window.addEventListener('dragover', function (e) {
    if (!hasFiles(e)) { return; }
    e.preventDefault();
    e.dataTransfer.dropEffect = 'copy';
    post('over', e);
  }, true);
  window.addEventListener('dragleave', function (e) {
    if (!hasFiles(e)) { return; }
    depth--;
    if (depth <= 0) {
      depth = 0;
      window.chrome.webview.postMessage('__WRY_DRAG_DROP__:leave:0:0');
    }
  }, true);
  window.addEventListener('drop', function (e) {
    if (!hasFiles(e)) { return; }
    e.preventDefault();
    depth = 0;
    post('drop', e);
  }, true);
})();
"#;

/// Subscribes a dedicated `WebMessageReceived` sink that turns the script's
/// messages into `DragDropEvent`s. A separate sink rather than a branch in
/// the ipc handler, so neither path holds the other's state.
pub(super) unsafe fn attach(
  webview: &ICoreWebView2,
  handler: Box<dyn Fn(DragDropEvent) -> bool>,
) -> Result<(), Error> {
  let mut token = 0i64;
  unsafe {
    webview.add_WebMessageReceived(
      &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let message = {
          let mut s = PWSTR::null();
          args.TryGetWebMessageAsString(&mut s)?;
          take_pwstr(s)
        };
        let Some(rest) = message.strip_prefix(MESSAGE_PREFIX) else {
          return Ok(());
        };
        let mut parts = rest.split(':');
        let kind = parts.next().unwrap_or_default();
        let x: i32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let y: i32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let event = match kind {
          "enter" => DragDropEvent::Enter {
            // The DOM exposes no paths before the drop (see module doc).
            paths: Vec::new(),
            position: (x, y),
          },
          "over" => DragDropEvent::Over { position: (x, y) },
          "leave" => DragDropEvent::Leave,
          "drop" => DragDropEvent::Drop {
            paths: dropped_paths(&args),
            position: (x, y),
          },
          _ => return Ok(()),
        };
        handler(event);
        Ok(())
      })),
      &mut token,
    )?;
  }
  Ok(())
}

/// The dropped files' full paths, via `ICoreWebView2File`. A file without a
/// path (dragged out of an archive or another virtual source) is skipped —
/// same outcome as the old CF_HDROP path, which never saw it at all.
fn dropped_paths(
  args: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2WebMessageReceivedEventArgs,
) -> Vec<PathBuf> {
  let mut paths = Vec::new();
  unsafe {
    let Ok(args2) = args.cast::<ICoreWebView2WebMessageReceivedEventArgs2>() else {
      return paths;
    };
    let Ok(objects) = args2.AdditionalObjects() else {
      return paths;
    };
    let mut count = 0u32;
    if objects.Count(&mut count).is_err() {
      return paths;
    }
    for i in 0..count {
      let Ok(unknown) = objects.GetValueAtIndex(i) else {
        continue;
      };
      let Ok(file) = unknown.cast::<ICoreWebView2File>() else {
        continue;
      };
      let mut p = PWSTR::null();
      if file.Path(&mut p).is_ok() {
        let path = take_pwstr(p);
        if !path.is_empty() {
          paths.push(PathBuf::from(path));
        }
      }
    }
  }
  paths
}
