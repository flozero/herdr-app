use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
};

use anyhow::Result;
use gpui::{
    Action, AnyElement, App, Context, Entity, Hsla, InteractiveElement as _, IntoElement as _,
    MouseButton, ParentElement as _, Pixels, ScrollHandle, StatefulInteractiveElement as _,
    Styled as _, Task, Window, anchored, deferred, div, point, prelude::FluentBuilder as _, px,
};
use gpui_base::{
    TextView,
    input::{
        CodeActionItem, DiagnosticSeverity, EditorState, Enter, Escape, IndentInline,
        InputOverlayKind, MoveDown, MoveUp, RopeExt as _,
    },
};
use lsp_types::{CompletionItem, Documentation, Hover, HoverContents, MarkedString, TextEdit};

use crate::entities::EntityHandle;

const VISIBLE_COMPLETIONS: usize = 10;
const MAX_COMPLETIONS: usize = 200;
const EDGE: gpui::Pixels = px(8.);
const HOVER_ROOM: gpui::Pixels = px(160.);
const HOVER_HEIGHT: gpui::Pixels = px(360.);
const RECENT_COMPLETIONS: usize = 100;
/// One `ctrl-shift-↑`/`↓` scrolls a popup by about three lines, as a wheel notch does.
const POPUP_STEP: Pixels = px(60.);

/// Resolves an accepted completion item (`completionItem/resolve`), for the
/// `additionalTextEdits` a server only fills in then, such as an import.
pub(crate) type CompletionResolver =
    Rc<dyn Fn(&CompletionItem, &mut Window, &mut App) -> Task<Result<Option<CompletionItem>>>>;

thread_local! {
    /// Labels accepted lately, newest last: they rank first among equal matches,
    /// as VS Code's "recently used" selection does.
    static RECENT: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn remember(label: &str) {
    RECENT.with_borrow_mut(|recent| {
        recent.retain(|seen| seen != label);
        recent.push(label.to_owned());
        if recent.len() > RECENT_COMPLETIONS {
            recent.remove(0);
        }
    });
}

/// 0 for the latest accepted label, then older ones; `usize::MAX` when never accepted.
fn recency(label: &str) -> usize {
    RECENT.with_borrow(|recent| {
        recent
            .iter()
            .rev()
            .position(|seen| seen == label)
            .unwrap_or(usize::MAX)
    })
}

#[derive(Default)]
pub(crate) struct EditorOverlay {
    items: RefCell<Vec<CompletionItem>>,
    shown: RefCell<Option<(u64, String)>>,
    selected: Cell<usize>,
    top: Cell<usize>,
    selection_hover: Cell<bool>,
    resolver: RefCell<Option<CompletionResolver>>,
    actions: RefCell<Vec<CodeActionItem>>,
    actions_shown: Cell<Option<u64>>,
    action_selected: Cell<usize>,
    /// The hover's or the completion documentation's scroll, and whether one
    /// of them is on screen for `ctrl-shift-↑`/`↓` to move.
    popup_scroll: ScrollHandle,
    popup_shown: Cell<bool>,
    popup_key: RefCell<String>,
}

impl EditorOverlay {
    pub(crate) fn install(self: &Rc<Self>, state: &Entity<EditorState>, cx: &mut App) {
        let overlay = self.clone();
        state.update(cx, |state, _| {
            state.set_overlay_action_handler(move |kind, action, window, cx| {
                overlay.handle(kind, action, window, cx)
            });
        });
    }

    pub(crate) fn set_resolver(&self, resolver: Option<CompletionResolver>) {
        *self.resolver.borrow_mut() = resolver;
    }

    /// A popup is drawn this frame; another one than last time starts at its top.
    fn show_popup(&self, key: String) {
        self.popup_shown.set(true);
        if *self.popup_key.borrow() != key {
            self.popup_scroll.set_offset(point(px(0.), px(0.)));
            *self.popup_key.borrow_mut() = key;
        }
    }

    /// Scrolls the hover or the completion documentation, if one is shown.
    pub(crate) fn scroll_popup(&self, down: bool) -> bool {
        if !self.popup_shown.get() {
            return false;
        }
        let offset = self.popup_scroll.offset();
        let max = self.popup_scroll.max_offset().y;
        let y = if down {
            offset.y - POPUP_STEP
        } else {
            offset.y + POPUP_STEP
        };
        self.popup_scroll
            .set_offset(point(offset.x, y.min(px(0.)).max(-max)));
        true
    }

    fn handle_code_action(
        &self,
        action: Box<dyn Action>,
        window: &mut Window,
        cx: &mut Context<EditorState>,
    ) -> bool {
        let count = self.actions.borrow().len();
        if count == 0 {
            return false;
        }
        if action.as_any().is::<MoveUp>() {
            self.action_selected
                .set((self.action_selected.get() + count - 1) % count);
            cx.notify();
            return true;
        }
        if action.as_any().is::<MoveDown>() {
            self.action_selected
                .set((self.action_selected.get() + 1) % count);
            cx.notify();
            return true;
        }
        if action.partial_eq(&Escape) {
            return true;
        }
        if Enter::is_primary(&*action) || action.partial_eq(&IndentInline) {
            let item = self.actions.borrow()[self.action_selected.get()].clone();
            cx.defer_in(window, move |state, window, cx| {
                perform(state, &item, window, cx);
            });
            return true;
        }
        false
    }

    fn handle(
        &self,
        kind: InputOverlayKind,
        action: Box<dyn Action>,
        window: &mut Window,
        cx: &mut Context<EditorState>,
    ) -> bool {
        if kind == InputOverlayKind::CodeAction {
            return self.handle_code_action(action, window, cx);
        }
        let count = self.items.borrow().len();
        if kind != InputOverlayKind::Completion || count == 0 {
            return false;
        }
        if action.as_any().is::<MoveUp>() {
            self.select((self.selected.get() + count - 1) % count);
            cx.notify();
            return true;
        }
        if action.as_any().is::<MoveDown>() {
            self.select((self.selected.get() + 1) % count);
            cx.notify();
            return true;
        }
        if action.partial_eq(&Escape) {
            return true;
        }
        // HERDR: Tab accepts the item too, as in VS Code.
        if Enter::is_primary(&*action) || action.partial_eq(&IndentInline) {
            let item = self.items.borrow()[self.selected.get()].clone();
            let resolver = self.resolver.borrow().clone();
            cx.defer_in(window, move |state, window, cx| {
                insert(state, &item, resolver, window, cx);
            });
            return true;
        }
        false
    }

    pub(crate) fn set_selection_hover(&self, on: bool) {
        self.selection_hover.set(on);
    }

    fn select(&self, index: usize) {
        self.selected.set(index);
        if index < self.top.get() {
            self.top.set(index);
        } else if index >= self.top.get() + VISIBLE_COMPLETIONS {
            self.top.set(index + 1 - VISIBLE_COMPLETIONS);
        }
    }

    fn refresh(&self, revision: u64, query: &str, items: &[CompletionItem]) {
        let current = Some((revision, query.to_owned()));
        if *self.shown.borrow() == current {
            return;
        }
        *self.items.borrow_mut() = filtered(items, query);
        *self.shown.borrow_mut() = current;
        self.selected.set(0);
        self.top.set(0);
    }

    fn clear(&self) {
        self.items.borrow_mut().clear();
        self.shown.borrow_mut().take();
    }
}

fn insert(
    state: &mut EditorState,
    item: &CompletionItem,
    resolver: Option<CompletionResolver>,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    let end = state.cursor();
    let start = state
        .completion_menu_state()
        .trigger_start_offset
        .unwrap_or(end)
        .min(end);
    remember(&item.label);
    state.insert_completion(item, start..end, window, cx);
    state.dismiss_completion_overlay(cx);
    // HERDR: the edits that come with the item, such as the `use` it needs.
    // A server that fills them in only on resolve is asked once it is accepted.
    match item
        .additional_text_edits
        .as_ref()
        .filter(|edits| !edits.is_empty())
    {
        Some(edits) => apply_additional(state, edits, window, cx),
        None => {
            if let Some(resolve) = resolver {
                let task = resolve(item, window, cx);
                cx.spawn_in(window, async move |state, cx| {
                    let Ok(Some(resolved)) = task.await else {
                        return;
                    };
                    if let Some(edits) = resolved
                        .additional_text_edits
                        .filter(|edits| !edits.is_empty())
                    {
                        state
                            .update_in(cx, |state, window, cx| {
                                apply_additional(state, &edits, window, cx)
                            })
                            .ok();
                    }
                })
                .detach();
            }
        }
    }
}

/// Applies edits away from the caret (an import at the top), the caret staying
/// on the text it was on.
fn apply_additional(
    state: &mut EditorState,
    edits: &[TextEdit],
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    let cursor = state.cursor();
    let mut edits = edits.to_vec();
    edits.sort_by(|a, b| {
        (b.range.start.line, b.range.start.character)
            .cmp(&(a.range.start.line, a.range.start.character))
    });
    let mut shift = 0isize;
    for edit in &edits {
        let start = state.text().position_to_offset(&edit.range.start);
        let end = state.text().position_to_offset(&edit.range.end);
        if end <= cursor {
            shift += edit.new_text.len() as isize - (end - start) as isize;
        }
    }
    state.apply_lsp_edits(&edits, window, cx);
    let at = (cursor as isize + shift).max(0) as usize;
    state.set_selected_range(at..at, cx);
}

fn perform(
    state: &mut EditorState,
    item: &CodeActionItem,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    state.perform_code_action(item, window, cx);
    state.dismiss_code_action_overlay(cx);
}

/// HERDR: ranked as editors do. How well the typed text matches comes first:
/// the same case as typed, then any case, then the start of a word inside it
/// (`snake_case`, `camelCase`), then scattered letters. Among equal matches the
/// items accepted lately come first, then the server's own order (its
/// `sortText`, where rust-analyzer puts what fits the expected type), then the
/// shorter label. A `preselect` item the server points at leads when nothing is
/// typed.
fn filtered(items: &[CompletionItem], query: &str) -> Vec<CompletionItem> {
    let mut ranked: Vec<(u8, usize, &CompletionItem)> = items
        .iter()
        .filter_map(|item| {
            let text = item.filter_text.as_deref().unwrap_or(&item.label);
            let tier = match_tier(query, text)?;
            let tier = if query.is_empty() && item.preselect == Some(true) {
                0
            } else {
                tier
            };
            Some((tier, recency(&item.label), item))
        })
        .collect();
    ranked.sort_by(|(a_tier, a_recent, a), (b_tier, b_recent, b)| {
        a_tier
            .cmp(b_tier)
            .then_with(|| a_recent.cmp(b_recent))
            .then_with(|| sort_key(a).cmp(sort_key(b)))
            .then_with(|| a.label.len().cmp(&b.label.len()))
    });
    ranked
        .into_iter()
        .take(MAX_COMPLETIONS)
        .map(|(_, _, item)| item.clone())
        .collect()
}

fn match_tier(query: &str, text: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(1);
    }
    if text.starts_with(query) {
        return Some(0);
    }
    let lower_query = query.to_lowercase();
    let lower_text = text.to_lowercase();
    if lower_text.starts_with(&lower_query) {
        return Some(1);
    }
    if word_starts(text).any(|at| text[at..].to_lowercase().starts_with(&lower_query)) {
        return Some(2);
    }
    is_subsequence(&lower_query, &lower_text).then_some(3)
}

/// Byte offsets where a word starts inside an identifier: after `_`, `:`, `.`
/// or `-`, and at an upper-case letter after a lower-case one.
fn word_starts(text: &str) -> impl Iterator<Item = usize> + '_ {
    let mut previous: Option<char> = None;
    text.char_indices().filter_map(move |(at, ch)| {
        let start = match previous {
            None => false,
            Some(before) => {
                (matches!(before, '_' | ':' | '.' | '-') && ch.is_alphanumeric())
                    || (before.is_lowercase() && ch.is_uppercase())
            }
        };
        previous = Some(ch);
        start.then_some(at)
    })
}

fn sort_key(item: &CompletionItem) -> &str {
    item.sort_text.as_deref().unwrap_or(&item.label)
}

fn is_subsequence(query: &str, text: &str) -> bool {
    let mut rest = text.chars();
    query.chars().all(|wanted| rest.any(|ch| ch == wanted))
}

fn markdown_of(hover: &Hover) -> String {
    let marked = |marked: &MarkedString| match marked {
        MarkedString::String(text) => text.clone(),
        MarkedString::LanguageString(code) => format!("```{}\n{}\n```", code.language, code.value),
    };
    match &hover.contents {
        HoverContents::Scalar(scalar) => marked(scalar),
        HoverContents::Array(parts) => parts.iter().map(marked).collect::<Vec<_>>().join("\n\n"),
        HoverContents::Markup(markup) => markup.value.clone(),
    }
}

/// What the selected completion is: its signature, then its documentation.
fn completion_doc(item: &CompletionItem) -> Option<String> {
    let detail = item
        .detail
        .as_deref()
        .filter(|detail| !detail.trim().is_empty())
        .map(|detail| format!("```\n{detail}\n```"));
    let documentation = item
        .documentation
        .as_ref()
        .map(|documentation| match documentation {
            Documentation::String(text) => text.clone(),
            Documentation::MarkupContent(markup) => markup.value.clone(),
        })
        .filter(|text| !text.trim().is_empty());
    let parts: Vec<String> = detail.into_iter().chain(documentation).collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn severity_color(severity: DiagnosticSeverity, error: Hsla) -> Hsla {
    match severity {
        DiagnosticSeverity::Error => error,
        DiagnosticSeverity::Warning => gpui::hsla(38. / 360., 0.92, 0.5, 1.),
        DiagnosticSeverity::Info => gpui::hsla(212. / 360., 0.8, 0.55, 1.),
        DiagnosticSeverity::Hint => gpui::hsla(0., 0., 0.55, 1.),
    }
}

pub(crate) fn overlays(
    handle: EntityHandle,
    state: &Entity<EditorState>,
    overlay: &Rc<EditorOverlay>,
    cx: &App,
) -> Vec<AnyElement> {
    let mut elements = Vec::new();
    overlay.popup_shown.set(false);
    if let Some(menu) = completion_menu(handle, state, overlay, cx) {
        elements.push(menu);
    }
    if let Some(menu) = code_action_menu(handle, state, overlay, cx) {
        elements.push(menu);
    }
    if let Some(popover) = hover_popover(handle, state, overlay, cx) {
        elements.push(popover);
    }
    elements
}

fn surface(cx: &App) -> gpui::Div {
    let colors = &gpui_base::Theme::global(cx).tokens.colors;
    div()
        .occlude()
        .bg(colors.surface)
        .text_color(colors.surface_foreground)
        .border_1()
        .border_color(colors.border)
        .rounded(px(6.))
}

fn completion_menu(
    handle: EntityHandle,
    state: &Entity<EditorState>,
    overlay: &Rc<EditorOverlay>,
    cx: &App,
) -> Option<AnyElement> {
    let editor = state.read(cx);
    let menu = editor.completion_menu_state();
    if !menu.open {
        overlay.clear();
        return None;
    }
    overlay.refresh(menu.revision(), &menu.query, &menu.items);
    let items = overlay.items.borrow();
    if items.is_empty() {
        return None;
    }
    let cursor = editor.cursor();
    let caret = editor.range_to_bounds(&(cursor..cursor))?;
    let colors = gpui_base::Theme::global(cx).tokens.colors;
    let top = overlay.top.get().min(items.len().saturating_sub(1));
    let rows = items
        .iter()
        .enumerate()
        .skip(top)
        .take(VISIBLE_COMPLETIONS)
        .map(|(index, item)| {
            let chosen = item.clone();
            let target = state.clone();
            let resolver = overlay.resolver.borrow().clone();
            let selected = index == overlay.selected.get();
            div()
                .id(("gpui-shell-editor-completion", index))
                .flex()
                .gap(px(12.))
                .px(px(8.))
                .py(px(2.))
                .rounded(px(4.))
                .when(selected, |row| row.bg(colors.selection))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    target.update(cx, |state, cx| {
                        insert(state, &chosen, resolver.clone(), window, cx)
                    });
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(item.label.clone()),
                )
                .when_some(item.detail.clone(), |row, detail| {
                    row.child(
                        div()
                            .max_w(px(220.))
                            .truncate()
                            .text_color(colors.muted_foreground)
                            .child(detail),
                    )
                })
                .into_any_element()
        })
        .collect::<Vec<_>>();
    let doc = items.get(overlay.selected.get()).and_then(completion_doc);
    if doc.is_some() {
        overlay.show_popup(format!(
            "completion:{}:{}",
            menu.revision(),
            overlay.selected.get()
        ));
    }
    let menu = surface(cx)
        .id(("gpui-shell-editor-completions", handle))
        .debug_selector(|| "editor-completions".into())
        .flex_none()
        .w(px(420.))
        .p(px(4.))
        .flex()
        .flex_col()
        .children(rows);
    // HERDR: the selected item's signature and documentation, beside the menu
    // and level with its top, as the hover shows them.
    let doc = doc.map(|text| {
        surface(cx)
            .id(("gpui-shell-editor-completion-doc", handle))
            .debug_selector(|| "editor-completion-doc".into())
            .flex_none()
            .w(px(420.))
            .max_h(HOVER_HEIGHT)
            .overflow_y_scroll()
            .track_scroll(&overlay.popup_scroll)
            .p(px(8.))
            .child(TextView::markdown(
                ("gpui-shell-editor-completion-doc-text", handle),
                text,
            ))
    });
    Some(
        deferred(
            anchored()
                .position(point(caret.left(), caret.bottom()))
                .snap_to_window_with_margin(px(8.))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(4.))
                        .child(menu)
                        .children(doc),
                ),
        )
        .with_priority(1)
        .into_any_element(),
    )
}

fn code_action_menu(
    handle: EntityHandle,
    state: &Entity<EditorState>,
    overlay: &Rc<EditorOverlay>,
    cx: &App,
) -> Option<AnyElement> {
    let editor = state.read(cx);
    let menu = editor.code_action_menu_state();
    if !menu.open || menu.items.is_empty() {
        overlay.actions.borrow_mut().clear();
        overlay.actions_shown.set(None);
        return None;
    }
    if overlay.actions_shown.get() != Some(menu.revision()) {
        *overlay.actions.borrow_mut() = menu.items.clone();
        overlay.actions_shown.set(Some(menu.revision()));
        overlay.action_selected.set(0);
    }
    let cursor = editor.cursor();
    let caret = editor.range_to_bounds(&(cursor..cursor))?;
    let colors = gpui_base::Theme::global(cx).tokens.colors;
    let rows = overlay
        .actions
        .borrow()
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let chosen = item.clone();
            let target = state.clone();
            div()
                .id(("gpui-shell-editor-code-action", index))
                .px(px(8.))
                .py(px(2.))
                .rounded(px(4.))
                .truncate()
                .when(index == overlay.action_selected.get(), |row| {
                    row.bg(colors.selection)
                })
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    target.update(cx, |state, cx| perform(state, &chosen, window, cx));
                })
                .child(item.action.title.clone())
                .into_any_element()
        })
        .collect::<Vec<_>>();
    let menu = surface(cx)
        .id(("gpui-shell-editor-code-actions", handle))
        .debug_selector(|| "editor-code-actions".into())
        .max_w(px(560.))
        .max_h(HOVER_HEIGHT)
        .overflow_y_scroll()
        .p(px(4.))
        .flex()
        .flex_col()
        .children(rows);
    Some(
        deferred(
            anchored()
                .position(point(caret.left(), caret.bottom()))
                .snap_to_window_with_margin(EDGE)
                .child(menu),
        )
        .with_priority(1)
        .into_any_element(),
    )
}

fn hover_popover(
    handle: EntityHandle,
    state: &Entity<EditorState>,
    overlay: &EditorOverlay,
    cx: &App,
) -> Option<AnyElement> {
    let editor = state.read(cx);
    if editor.completion_menu_state().open {
        return None;
    }
    let hover = editor.hover_popover().cloned();
    let diagnostic = if overlay.selection_hover.get() {
        hover.as_ref().and_then(|hover| {
            editor
                .diagnostics()
                .and_then(|set| set.range(hover.symbol_range.clone()).next().cloned())
                .map(Rc::new)
        })
    } else {
        editor.diagnostic_popover()
    };
    let range: Range<usize> = hover
        .as_ref()
        .map(|hover| hover.symbol_range.clone())
        .or_else(|| diagnostic.as_ref().map(|entry| entry.range.clone()))?;
    let bounds = editor.range_to_bounds(&range)?;
    overlay.show_popup(format!("hover:{:?}", range));
    let room_above = bounds.top() - EDGE;
    let above = room_above >= HOVER_ROOM;
    let colors = gpui_base::Theme::global(cx).tokens.colors;
    let content = surface(cx)
        .id(("gpui-shell-editor-hover", handle))
        .debug_selector(|| "editor-hover".into())
        .max_w(px(560.))
        .max_h(if above {
            room_above.min(HOVER_HEIGHT)
        } else {
            HOVER_HEIGHT
        })
        .overflow_y_scroll()
        .track_scroll(&overlay.popup_scroll)
        .p(px(8.))
        .flex()
        .flex_col()
        .gap(px(6.))
        .when_some(diagnostic, |popover, entry| {
            popover.child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(3.))
                            .flex_none()
                            .rounded(px(2.))
                            .bg(severity_color(entry.severity, colors.destructive)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .child(entry.message.clone()),
                    )
                    .when_some(entry.source.clone(), |row, source| {
                        row.child(
                            div()
                                .flex_none()
                                .text_color(colors.muted_foreground)
                                .child(source),
                        )
                    }),
            )
        })
        .when_some(
            hover
                .map(|hover| markdown_of(&hover.hover))
                .filter(|text| !text.trim().is_empty()),
            |popover, text| {
                popover.child(TextView::markdown(
                    ("gpui-shell-editor-hover-text", handle),
                    text,
                ))
            },
        );
    Some(
        deferred(
            anchored()
                .position(if above {
                    bounds.origin
                } else {
                    point(bounds.left(), bounds.bottom())
                })
                .anchor(if above {
                    gpui::Anchor::BottomLeft
                } else {
                    gpui::Anchor::TopLeft
                })
                .snap_to_window_with_margin(EDGE)
                .child(
                    div()
                        .when(above, |gap| gap.pb(px(4.)))
                        .when(!above, |gap| gap.pt(px(4.)))
                        .child(content),
                ),
        )
        .with_priority(1)
        .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str, sort: &str) -> CompletionItem {
        CompletionItem {
            label: label.into(),
            sort_text: Some(sort.into()),
            ..Default::default()
        }
    }

    fn labels(items: &[CompletionItem], query: &str) -> Vec<String> {
        filtered(items, query)
            .into_iter()
            .map(|item| item.label)
            .collect()
    }

    #[test]
    fn completions_rank_by_match_then_recent_use_then_the_server() {
        let items = [
            item("to_string", "2"),
            item("into_iter", "1"),
            item("ToOwned", "0"),
            item("to_owned", "3"),
            item("trim_start", "4"),
            item("as_str", "5"),
        ];
        // Same case first, then any case, then a word start, then scattered letters.
        assert_eq!(
            labels(&items, "to"),
            ["to_string", "to_owned", "ToOwned", "into_iter"]
        );
        assert_eq!(labels(&items, "st"), ["to_string", "trim_start", "as_str"]);
        // A label just accepted leads its tier.
        remember("to_owned");
        assert_eq!(
            labels(&items, "to"),
            ["to_owned", "to_string", "ToOwned", "into_iter"]
        );
        // Nothing typed: the server's order, after the recent one.
        assert_eq!(
            labels(&items, "")[..3],
            ["to_owned", "ToOwned", "into_iter"]
        );
    }
}
