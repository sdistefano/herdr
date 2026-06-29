//! Link-hints mode (tmux-thumbs style).
//!
//! Scans the focused pane's visible viewport for `http(s)` URLs, overlays a
//! short label on each, and copies the matched URL to the clipboard when the
//! user types its label. The state is pure TUI presentation state and lives
//! beside copy mode in the client layer; nothing here touches the runtime
//! protocol. Rendering lives in `crate::ui::panes`.

use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use tracing::debug;

use crate::{
    app::{
        actions::{safe_web_url, urls_in_row},
        state::{LinkHint, LinkHintState},
        App, AppState, Mode,
    },
    input::TerminalKey,
    layout::PaneId,
    selection::Selection,
    terminal::TerminalRuntimeRegistry,
};

/// Characters used to build hint labels, home-row first so the common matches
/// are the fastest to type.
const HINT_ALPHABET: &str = "asdfghjklqwertyuiopzxcvbnm";

impl App {
    pub(crate) fn handle_link_hint_key(&mut self, key: TerminalKey) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        self.state.update_dismissed = true;
        self.state.handle_link_hint_key(key);
        if let Some(content) = self.state.request_clipboard_write.take() {
            if self
                .event_tx
                .try_send(crate::events::AppEvent::ClipboardWrite { content })
                .is_err()
            {
                tracing::warn!("failed to queue clipboard write event");
            }
        }
    }
}

impl AppState {
    /// Enters link-hints mode for the focused pane.
    ///
    /// Collects the visible URL targets and assigns each a label. If no URLs
    /// are visible the mode is not entered, mirroring how a no-op keypress
    /// leaves the user where they were.
    pub(crate) fn enter_link_hint_mode(&mut self, terminal_runtimes: &TerminalRuntimeRegistry) {
        let Some(ws_idx) = self.active else {
            return;
        };
        let Some(pane_id) = self
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.focused_pane_id())
        else {
            return;
        };
        let Some(info) = self.pane_info_by_id(pane_id).cloned() else {
            return;
        };
        if info.inner_rect.width == 0 || info.inner_rect.height == 0 {
            return;
        }

        let targets =
            self.collect_link_hint_targets(terminal_runtimes, ws_idx, pane_id, info.inner_rect);
        if targets.is_empty() {
            debug!("link hints: no urls visible in focused pane");
            return;
        }

        let labels = assign_hint_labels(targets.len());
        let hints = targets
            .into_iter()
            .zip(labels)
            .map(|((row, col, url), label)| LinkHint {
                label,
                url,
                row,
                col,
            })
            .collect();
        self.link_hint = Some(LinkHintState {
            pane_id,
            hints,
            typed: String::new(),
        });
        self.mode = Mode::LinkHint;
    }

    pub(crate) fn handle_link_hint_key(&mut self, key: TerminalKey) {
        match key.code {
            KeyCode::Esc => {
                self.exit_link_hint_mode();
                return;
            }
            KeyCode::Backspace => {
                if let Some(state) = self.link_hint.as_mut() {
                    state.typed.pop();
                }
                return;
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.exit_link_hint_mode();
                return;
            }
            _ => {}
        }

        let Some(ch) = link_hint_input_char(key) else {
            return;
        };
        let Some(state) = self.link_hint.as_ref() else {
            return;
        };

        let mut candidate = state.typed.clone();
        candidate.push(ch);

        // Ignore keys that cannot complete any label so a stray keypress does
        // not disturb the prefix typed so far.
        if !state
            .hints
            .iter()
            .any(|hint| hint.label.starts_with(&candidate))
        {
            return;
        }

        let matched_url = state
            .hints
            .iter()
            .find(|hint| hint.label == candidate)
            .map(|hint| hint.url.clone());

        match matched_url {
            // A fully typed label copies the URL and leaves the mode. The outer
            // `App` wrapper drains `request_clipboard_write` into the event loop.
            Some(url) => {
                self.request_clipboard_write = Some(url.into_bytes());
                self.exit_link_hint_mode();
            }
            None => {
                if let Some(state) = self.link_hint.as_mut() {
                    state.typed = candidate;
                }
            }
        }
    }

    fn exit_link_hint_mode(&mut self) {
        self.link_hint = None;
        self.mode = if self.active.is_some() {
            Mode::Terminal
        } else {
            Mode::Navigate
        };
    }

    /// Collects labelable URL targets in a pane's visible viewport.
    ///
    /// Targets come from two sources: OSC-8 hyperlinks (whose anchor text may
    /// not itself look like a URL) and plain-text `http(s)` URLs. Results are
    /// returned in pane-relative `(row, col, url)` form, ordered top-to-bottom
    /// and left-to-right, with one target per on-screen position.
    fn collect_link_hint_targets(
        &self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        ws_idx: usize,
        pane_id: PaneId,
        inner: Rect,
    ) -> Vec<(u16, u16, String)> {
        let Some(rt) = self.runtime_for_pane_in_workspace(terminal_runtimes, ws_idx, pane_id)
        else {
            return Vec::new();
        };

        let mut targets: Vec<(u16, u16, String)> = Vec::new();

        // OSC-8 hyperlinks: `visible_hyperlinks` reports one entry per linked
        // cell in absolute screen coords. Index them so we can keep only the
        // left edge of each contiguous same-URI run, then map to pane coords.
        let link_uris: std::collections::HashMap<(u16, u16), String> = rt
            .visible_hyperlinks(inner)
            .into_iter()
            .map(|((x, y), _symbol, uri)| ((y, x), uri))
            .collect();
        for (&(y, x), uri) in &link_uris {
            let Some(url) = safe_web_url(uri) else {
                continue;
            };
            let left_is_same_link = x
                .checked_sub(1)
                .and_then(|left| link_uris.get(&(y, left)))
                .is_some_and(|left_uri| left_uri == uri);
            if left_is_same_link {
                continue;
            }
            targets.push((
                y.saturating_sub(inner.y),
                x.saturating_sub(inner.x),
                url.to_owned(),
            ));
        }

        // Plain-text URLs: scan each visible row for http(s) spans.
        let metrics = self.pane_scroll_metrics(terminal_runtimes, pane_id);
        for row in 0..inner.height {
            let selection =
                Selection::range(pane_id, row, 0, inner.width.saturating_sub(1), metrics);
            let Some(text) = rt.extract_selection(&selection) else {
                continue;
            };
            for (col, url) in urls_in_row(&text) {
                targets.push((row, col, url));
            }
        }

        // Order targets, then drop duplicates that share an on-screen position.
        // The sort is stable, so OSC-8 entries (pushed first) win over a
        // plain-text match at the same cell and the authoritative URI is kept.
        targets.sort_by_key(|(row, col, _)| (*row, *col));
        targets.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
        targets
    }
}

/// Resolves a key event to the lowercase label character it represents, or
/// `None` for keys that are not label input (modifiers, non-character keys).
fn link_hint_input_char(key: TerminalKey) -> Option<char> {
    if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
        return None;
    }
    match key.code {
        KeyCode::Char(ch) => Some(ch.to_ascii_lowercase()),
        _ => None,
    }
}

/// Assigns one fixed-width label per target.
///
/// All labels share the smallest width whose alphabet permutations cover
/// `count`, which makes them a prefix-free code: a match always needs exactly
/// `width` keystrokes and never collides with a shorter label. For the common
/// case of `count <= 26`, every label is a single keystroke.
fn assign_hint_labels(count: usize) -> Vec<String> {
    if count == 0 {
        return Vec::new();
    }
    let alphabet: Vec<char> = HINT_ALPHABET.chars().collect();
    let base = alphabet.len();

    let mut width = 1;
    let mut capacity = base;
    while capacity < count {
        width += 1;
        capacity = capacity.saturating_mul(base);
    }

    (0..count)
        .map(|index| {
            let mut remainder = index;
            let mut chars = vec![alphabet[0]; width];
            for slot in (0..width).rev() {
                chars[slot] = alphabet[remainder % base];
                remainder /= base;
            }
            chars.into_iter().collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::app_for_mouse_test;
    use super::*;
    use crate::{events::AppEvent, layout::PaneId, workspace::Workspace};
    use ratatui::layout::Rect;

    fn app_with_link_screen(bytes: &[u8]) -> (App, PaneId) {
        let mut app = app_for_mouse_test();
        let mut ws = Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        let pane_infos = ws.tabs[0].layout.panes(Rect::new(0, 0, 60, 6));
        let info = pane_infos[0].clone();
        ws.tabs[0].runtimes.insert(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(
                info.inner_rect.width,
                info.inner_rect.height,
                bytes,
            ),
        );
        app.state.workspaces = vec![ws];
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.mode = Mode::Terminal;
        app.state.view.pane_infos = pane_infos;
        (app, pane_id)
    }

    fn type_label(app: &mut App, label: &str) {
        for ch in label.chars() {
            app.handle_link_hint_key(TerminalKey::new(KeyCode::Char(ch), KeyModifiers::empty()));
        }
    }

    #[tokio::test]
    async fn enter_link_hint_mode_labels_visible_urls() {
        let (mut app, pane_id) =
            app_with_link_screen(b"open https://example.com/a then https://example.com/b\r\n");
        app.state.enter_link_hint_mode(&app.terminal_runtimes);

        assert_eq!(app.state.mode, Mode::LinkHint);
        let state = app.state.link_hint.clone().expect("link hint state");
        assert_eq!(state.pane_id, pane_id);
        let urls: Vec<&str> = state.hints.iter().map(|h| h.url.as_str()).collect();
        assert_eq!(urls, vec!["https://example.com/a", "https://example.com/b"]);
        // Labels are ordered left-to-right and single-char for a small count.
        assert_eq!(state.hints[0].label, "a");
        assert_eq!(state.hints[1].label, "s");
    }

    #[tokio::test]
    async fn typing_label_copies_url_and_exits() {
        let (mut app, _) =
            app_with_link_screen(b"open https://example.com/a then https://example.com/b\r\n");
        app.state.enter_link_hint_mode(&app.terminal_runtimes);
        let second = app.state.link_hint.clone().expect("link hint").hints[1].clone();

        type_label(&mut app, &second.label);

        match app.event_rx.try_recv().expect("clipboard event") {
            AppEvent::ClipboardWrite { content } => {
                assert_eq!(content, b"https://example.com/b");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(app.state.link_hint.is_none());
    }

    #[tokio::test]
    async fn esc_cancels_without_copying() {
        let (mut app, _) = app_with_link_screen(b"see https://example.com/a\r\n");
        app.state.enter_link_hint_mode(&app.terminal_runtimes);
        assert_eq!(app.state.mode, Mode::LinkHint);

        app.handle_link_hint_key(TerminalKey::new(KeyCode::Esc, KeyModifiers::empty()));

        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(app.state.link_hint.is_none());
        assert!(app.event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn no_visible_urls_does_not_enter_mode() {
        let (mut app, _) = app_with_link_screen(b"nothing to copy here\r\n");
        app.state.enter_link_hint_mode(&app.terminal_runtimes);

        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(app.state.link_hint.is_none());
    }

    #[tokio::test]
    async fn unmatched_key_keeps_mode_active() {
        let (mut app, _) =
            app_with_link_screen(b"a https://example.com/a s https://example.com/b\r\n");
        app.state.enter_link_hint_mode(&app.terminal_runtimes);

        // 'z' starts no label here, so it is ignored and the mode stays active.
        app.handle_link_hint_key(TerminalKey::new(KeyCode::Char('z'), KeyModifiers::empty()));

        assert_eq!(app.state.mode, Mode::LinkHint);
        assert_eq!(app.state.link_hint.expect("link hint").typed, "");
        assert!(app.event_rx.try_recv().is_err());
    }

    #[test]
    fn labels_are_unique_fixed_width_and_prefix_free() {
        for count in [1usize, 5, 26, 27, 52, 100] {
            let labels = assign_hint_labels(count);
            assert_eq!(labels.len(), count);
            let width = labels[0].chars().count();
            assert!(
                labels.iter().all(|label| label.chars().count() == width),
                "labels must share width for count {count}"
            );
            let unique: std::collections::HashSet<_> = labels.iter().collect();
            assert_eq!(
                unique.len(),
                count,
                "labels must be unique for count {count}"
            );
        }
    }

    #[test]
    fn labels_widen_only_when_alphabet_is_exhausted() {
        assert_eq!(assign_hint_labels(1)[0].chars().count(), 1);
        assert_eq!(assign_hint_labels(26)[0].chars().count(), 1);
        assert_eq!(assign_hint_labels(27)[0].chars().count(), 2);
        assert!(assign_hint_labels(0).is_empty());
    }
}
