//! UI-thread IME events are queued, then applied on GPUI's native thread.
//!
//! Java's hidden `EditText` holds the focused field's real text. Each batch of keyboard
//! edits arrives as the `EditText`'s whole new state ([`enqueue_state`]); [`drain`] applies
//! the difference to GPUI, and [`reconcile`] sends changes GPUI made on its own (a tap that
//! moved the caret, a cleared composer, a newly focused field) back to Java after the frame.
//! Java is only written to when the two differ: every write restarts the keyboard.

use crate::ime_mirror::{plan_edits, pure_insertion, same_content, tail_rewrite, Edit, FieldState};
use gpui::{
    DispatchEventResult, KeyDownEvent, Keystroke, Modifiers, PlatformInput, PlatformInputHandler,
};
use mobile_ime_core::{ime_delete_surrounding_range, Focus, Lease, Owner};
use parking_lot::Mutex;
use std::{cell::RefCell, collections::VecDeque, ops::Range, rc::Rc};

struct SessionState {
    focus: Focus,
    next_activation: u64,
    composing: bool,
    events: VecDeque<Queued>,
    /// What Java's `EditText` holds, as far as this thread knows.
    java: FieldState,
    /// The last Java edit applied in this session.
    acked_seq: u64,
    /// Java still holds an earlier session's text and must be sent the field's.
    stale: bool,
}

impl SessionState {
    const fn new() -> Self {
        Self {
            focus: Focus::new(),
            next_activation: 0,
            composing: false,
            events: VecDeque::new(),
            java: FieldState {
                text: String::new(),
                selection: 0..0,
                composing: None,
            },
            acked_seq: 0,
            stale: false,
        }
    }

    fn start_session(&mut self) -> Lease {
        self.next_activation = self.next_activation.wrapping_add(1);
        let owner = Owner {
            window: 0,
            editor: 0,
            activation: self.next_activation,
        };
        let lease = self.focus.activate(owner);
        self.events.clear();
        self.composing = false;
        self.java = FieldState::default();
        self.acked_seq = 0;
        self.stale = false;
        lease
    }

    fn current_lease(&self) -> Option<Lease> {
        self.focus.current()
    }

    fn enqueue(&mut self, event: Queued) -> bool {
        if self
            .current_lease()
            .is_some_and(|lease| lease.generation() == event.session())
        {
            self.events.push_back(event);
            true
        } else {
            false
        }
    }
}

/// What [`reconcile`] has to send to Java.
#[derive(Debug, PartialEq, Eq)]
enum Sync {
    Nothing,
    /// The caret moved in GPUI. Java ignores this if it has edited since `acked_seq`.
    Selection {
        session: u64,
        acked_seq: u64,
        selection: Range<usize>,
    },
    /// The text differs: replace Java's, under a new session so edits it made to the old
    /// text are dropped instead of landing at the wrong offsets.
    Buffer {
        session: u64,
    },
}

impl SessionState {
    fn plan_sync(&mut self, text: &str, selection: Range<usize>) -> Sync {
        // Edits still queued are newer than what was just read from the field. They are
        // applied before the next frame, which reconciles again.
        if !self.events.is_empty() {
            return Sync::Nothing;
        }
        let Some(lease) = self.current_lease() else {
            return Sync::Nothing;
        };
        if self.stale || !same_content(text, &self.java.text) {
            let session = self.start_session().generation();
            self.java = FieldState {
                text: text.to_owned(),
                selection,
                composing: None,
            };
            return Sync::Buffer { session };
        }
        if self.java.composing.is_some() || self.java.selection == selection {
            return Sync::Nothing;
        }
        self.java.selection = selection.clone();
        Sync::Selection {
            session: lease.generation(),
            acked_seq: self.acked_seq,
            selection,
        }
    }
}

static STATE: Mutex<SessionState> = Mutex::new(SessionState::new());

pub(super) struct ImeEvent {
    pub session: u64,
    pub kind: i32,
    pub text: String,
    pub start: usize,
    pub end: usize,
}

enum Queued {
    Event(ImeEvent),
    State {
        session: u64,
        seq: u64,
        state: FieldState,
    },
}

impl Queued {
    fn session(&self) -> u64 {
        match self {
            Queued::Event(event) => event.session,
            Queued::State { session, .. } => *session,
        }
    }
}

pub(super) fn new_session() -> u64 {
    STATE.lock().start_session().generation()
}

pub(super) fn enqueue(event: ImeEvent) {
    if STATE.lock().enqueue(Queued::Event(event)) {
        crate::mark_text_input_dirty();
    }
}

/// Queue the `EditText`'s whole state after a batch of edits. `seq` counts such batches
/// within the session.
pub(super) fn enqueue_state(session: u64, seq: u64, state: FieldState) {
    if STATE.lock().enqueue(Queued::State {
        session,
        seq,
        state,
    }) {
        crate::mark_text_input_dirty();
    }
}

pub(super) fn drain(
    slot: &Rc<RefCell<Option<PlatformInputHandler>>>,
    input: &mut dyn FnMut(PlatformInput) -> DispatchEventResult,
) {
    let (lease, events) = {
        let mut state = STATE.lock();
        let lease = state.current_lease();
        let events = std::mem::take(&mut state.events);
        (lease, events)
    };
    let Some(lease) = lease else {
        return;
    };
    for event in events {
        {
            let state = STATE.lock();
            let current_owner = state.current_lease().map(Lease::owner);
            if event.session() != lease.generation() || !state.focus.accepts(lease, current_owner) {
                continue;
            }
        }
        let event = match event {
            Queued::Event(event) => event,
            Queued::State { seq, state, .. } => {
                apply_state(slot, lease, seq, state);
                continue;
            }
        };
        if event.kind == 4 {
            finish_composition(slot);
            input(PlatformInput::KeyDown(KeyDownEvent {
                keystroke: Keystroke {
                    key: "escape".into(),
                    key_char: None,
                    modifiers: Modifiers::default(),
                },
                is_held: false,
                prefer_character_input: false,
            }));
            continue;
        }
        // No RefCell borrow spans a GPUI update (which may replace the handler).
        let Some(mut handler) = slot.borrow_mut().take() else {
            forward_legacy_text(event.kind, &event.text, event.start, |text| {
                crate::dispatch_text_input(text);
            });
            continue;
        };
        match event.kind {
            0 => {
                STATE.lock().composing = true;
                handler.replace_and_mark_text_in_range(
                    None,
                    &event.text,
                    Some(event.start..event.end),
                );
            }
            1 => {
                STATE.lock().composing = false;
                handler.replace_text_in_range(None, &event.text);
                handler.unmark_text();
            }
            2 | 3 => {
                if let Some(selection) = handler.selected_text_range(false) {
                    let mut adjusted = None;
                    if let Some(text) = handler.text_for_range(0..usize::MAX, &mut adjusted) {
                        let range = ime_delete_surrounding_range(
                            &text,
                            selection.range,
                            event.start,
                            event.end,
                            event.kind == 3,
                        );
                        handler.replace_text_in_range(Some(range), "");
                    }
                }
            }
            _ => {}
        }
        restore_handler(slot, lease, handler);
    }
}

/// Put a handler back after an update, unless the update switched to a different input.
fn restore_handler(
    slot: &Rc<RefCell<Option<PlatformInputHandler>>>,
    lease: Lease,
    handler: PlatformInputHandler,
) {
    let still_active = {
        let state = STATE.lock();
        state
            .focus
            .accepts(lease, state.current_lease().map(Lease::owner))
    };
    if still_active {
        let mut current = slot.borrow_mut();
        if current.is_none() {
            *current = Some(handler);
        }
    }
}

fn field_text(handler: &mut PlatformInputHandler) -> Option<String> {
    handler.text_for_range(0..usize::MAX, &mut None)
}

/// Apply the difference between Java's previous state and `next` to the focused field.
fn apply_state(
    slot: &Rc<RefCell<Option<PlatformInputHandler>>>,
    lease: Lease,
    seq: u64,
    next: FieldState,
) {
    // Record what Java holds, not what the field ends up with. If the field refuses or
    // rewrites the edit (a line break in a one-line input), `reconcile` sees the
    // difference and corrects Java.
    let previous = {
        let mut state = STATE.lock();
        state.acked_seq = seq;
        state.composing = next.composing.is_some();
        std::mem::replace(&mut state.java, next.clone())
    };
    // No RefCell borrow spans a GPUI update (which may replace the handler).
    let Some(mut handler) = slot.borrow_mut().take() else {
        let (deleted, typed) = tail_rewrite(&previous.text, &next.text);
        for _ in 0..deleted {
            crate::dispatch_text_input("\x08");
        }
        if !typed.is_empty() {
            crate::dispatch_text_input(&typed);
        }
        return;
    };

    if field_text(&mut handler).is_some_and(|text| !same_content(&text, &previous.text)) {
        // The app changed the field since Java last saw it, so Java's offsets mean
        // nothing here. Keep what was typed, at the field's own caret.
        if let Some(typed) = pure_insertion(&previous, &next) {
            handler.replace_text_in_range(None, &typed);
        }
        let mut state = STATE.lock();
        state.composing = false;
        state.stale = true;
        drop(state);
        restore_handler(slot, lease, handler);
        return;
    }

    for edit in plan_edits(&previous, &next) {
        match edit {
            Edit::Replace { range, text } => handler.replace_text_in_range(Some(range), &text),
            Edit::Mark {
                range,
                text,
                selection,
            } => handler.replace_and_mark_text_in_range(Some(range), &text, Some(selection)),
            Edit::Unmark => handler.unmark_text(),
        }
    }
    if handler
        .selected_text_range(false)
        .is_some_and(|current| current.range != next.selection)
    {
        handler.set_selected_text_range(next.selection);
    }
    restore_handler(slot, lease, handler);
}

/// Bring Java's `EditText` in line with the focused field. Runs after a frame, never from
/// `set_input_handler`: GPUI calls that while drawing, when the field cannot be read.
pub(super) fn reconcile(slot: &Rc<RefCell<Option<PlatformInputHandler>>>) {
    if !super::jni::keyboard_mirrors_text() {
        return;
    }
    let Some(lease) = STATE.lock().current_lease() else {
        return;
    };
    let Some(mut handler) = slot.borrow_mut().take() else {
        return;
    };
    let text = field_text(&mut handler);
    let selection = handler.selected_text_range(false);
    restore_handler(slot, lease, handler);
    let (Some(text), Some(selection)) = (text, selection) else {
        return;
    };
    let sync = STATE.lock().plan_sync(&text, selection.range.clone());
    match sync {
        Sync::Nothing => {}
        Sync::Selection {
            session,
            acked_seq,
            selection,
        } => super::jni::sync_keyboard_selection(session, acked_seq, selection),
        Sync::Buffer { session } => {
            super::jni::sync_keyboard_buffer(session, &text, selection.range)
        }
    }
}

fn unmark_active_composition(slot: &Rc<RefCell<Option<PlatformInputHandler>>>) -> bool {
    let was_composing = {
        let mut state = STATE.lock();
        std::mem::replace(&mut state.composing, false)
    };
    if !was_composing {
        return false;
    }
    let handler = slot.borrow_mut().take();
    if let Some(mut handler) = handler {
        handler.unmark_text();
        let mut current = slot.borrow_mut();
        if current.is_none() {
            *current = Some(handler);
        }
    }
    true
}

pub(super) fn finish_composition(slot: &Rc<RefCell<Option<PlatformInputHandler>>>) {
    if unmark_active_composition(slot) {
        restart_keyboard_session();
    }
}

/// Drop the keyboard's composition and any edit still on its way. With a mirrored field,
/// [`reconcile`] then hands Java the field's text; otherwise Java is cleared now.
fn restart_keyboard_session() {
    if super::jni::keyboard_mirrors_text() {
        let mut state = STATE.lock();
        state.start_session();
        state.stale = true;
        drop(state);
        crate::mark_text_input_dirty();
    } else {
        super::jni::reset_keyboard_composition();
    }
}

pub(super) fn should_reset_for_focus_change<T: PartialEq>(
    previous: Option<T>,
    next: Option<T>,
) -> bool {
    previous.is_some() && previous != next
}

/// Reset any active composition and advance the IME session when focus moves
/// to a different GPUI input field, propagating the new session ID to Java's
/// `InputConnection` so stale events from the previous field are dropped
/// without desyncing subsequent input.
pub(super) fn reset_for_field_change(slot: &Rc<RefCell<Option<PlatformInputHandler>>>) {
    let _ = unmark_active_composition(slot);
    restart_keyboard_session();
}

/// Keep the original TextInput callback contract for clients without a platform
/// input handler. Its backspace sentinel deletes one character per callback;
/// exact UTF-16 ranges and forward deletion require PlatformInputHandler.
fn forward_legacy_text(kind: i32, text: &str, before: usize, mut dispatch: impl FnMut(&str)) {
    match kind {
        1 => dispatch(text),
        2 | 3 => {
            for _ in 0..before {
                dispatch("\x08");
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{
        forward_legacy_text, should_reset_for_focus_change, ImeEvent, Queued, SessionState, Sync,
    };
    use crate::ime_mirror::FieldState;
    use mobile_ime_core::ime_delete_surrounding_range;

    #[test]
    fn focus_change_reset_only_triggers_when_leaving_an_identified_field() {
        // Initial focus or re-focus after FocusLost.
        assert!(!should_reset_for_focus_change(None, Some(1)));
        // Same field repainted or temporarily taken and re-set.
        assert!(!should_reset_for_focus_change(Some(1), Some(1)));
        // Direct focus switch to a different field.
        assert!(should_reset_for_focus_change(Some(1), Some(2)));
        // Switch from a focus-identified field to an unidentified handler.
        assert!(should_reset_for_focus_change(Some(1), None));
        // Repeated repaint of an unidentified handler.
        assert!(!should_reset_for_focus_change::<u64>(None, None));
    }

    #[test]
    fn legacy_inputs_receive_commits_and_backspace_sentinels() {
        let mut received = Vec::new();
        for (kind, text, before) in [(0, "ni", 0), (1, "你", 0), (2, "", 1), (3, "", 2)] {
            forward_legacy_text(kind, text, before, |text| received.push(text.to_owned()));
        }
        assert_eq!(received, vec!["你", "\x08", "\x08", "\x08"]);
    }

    #[test]
    fn deletion_preserves_surrogate_pairs() {
        assert_eq!(
            ime_delete_surrounding_range("你😀好", 3..3, 1, 0, false),
            1..3
        );
        assert_eq!(
            ime_delete_surrounding_range("你😀好", 1..1, 0, 1, false),
            1..3
        );
        assert_eq!(
            ime_delete_surrounding_range("你😀好", 3..3, 2, 0, true),
            0..3
        );
        assert_eq!(
            ime_delete_surrounding_range("你😀好", 1..1, 0, 2, true),
            1..4
        );
        assert_eq!(
            ime_delete_surrounding_range("你😀好", 0..0, 99, 99, true),
            0..4
        );
    }

    #[test]
    fn new_session_drops_stale_events_and_invalidates_old_lease() {
        let mut state = SessionState::new();
        let first = state.start_session();
        assert!(state.enqueue(Queued::Event(ImeEvent {
            session: first.generation(),
            kind: 0,
            text: "한".into(),
            start: 1,
            end: 1,
        })));
        let second = state.start_session();
        assert_ne!(first.generation(), second.generation());
        assert!(state.events.is_empty());
        assert!(!state.enqueue(Queued::Event(ImeEvent {
            session: first.generation(),
            kind: 1,
            text: "한".into(),
            start: 1,
            end: 1,
        })));
        assert!(!state
            .focus
            .accepts(first, state.current_lease().map(|l| l.owner())));
        assert!(state
            .focus
            .accepts(second, state.current_lease().map(|l| l.owner())));
    }

    fn java(text: &str, caret: usize) -> FieldState {
        FieldState {
            text: text.into(),
            selection: caret..caret,
            composing: None,
        }
    }

    #[test]
    fn matching_state_is_never_written_back() {
        let mut state = SessionState::new();
        let session = state.start_session().generation();
        state.java = java("hello", 5);
        assert_eq!(state.plan_sync("hello", 5..5), Sync::Nothing);
        // A masked field shows bullets for what Java holds.
        assert_eq!(state.plan_sync("•••••", 5..5), Sync::Nothing);
        assert_eq!(state.current_lease().unwrap().generation(), session);
    }

    #[test]
    fn caret_moves_keep_the_session_and_wait_for_composition() {
        let mut state = SessionState::new();
        let session = state.start_session().generation();
        state.java = java("hello", 5);
        state.acked_seq = 7;
        assert_eq!(
            state.plan_sync("hello", 2..2),
            Sync::Selection {
                session,
                acked_seq: 7,
                selection: 2..2
            }
        );
        assert_eq!(state.plan_sync("hello", 2..2), Sync::Nothing);
        state.java.composing = Some(0..5);
        assert_eq!(state.plan_sync("hello", 3..3), Sync::Nothing);
    }

    #[test]
    fn app_edits_start_a_session_and_wait_for_queued_keys() {
        let mut state = SessionState::new();
        let session = state.start_session().generation();
        state.java = java("hello", 5);
        assert!(state.enqueue(Queued::State {
            session,
            seq: 1,
            state: java("hellox", 6),
        }));
        assert_eq!(state.plan_sync("", 0..0), Sync::Nothing);
        state.events.clear();
        let Sync::Buffer { session: next } = state.plan_sync("", 0..0) else {
            panic!("a cleared composer must be sent to Java");
        };
        assert_ne!(next, session);
        assert_eq!(state.java, java("", 0));
        assert!(!state.enqueue(Queued::State {
            session,
            seq: 2,
            state: java("helloxy", 7),
        }));
        // After a field change the text is sent even if it happens to match.
        state.stale = true;
        assert!(matches!(state.plan_sync("", 0..0), Sync::Buffer { .. }));
        assert_eq!(state.plan_sync("", 0..0), Sync::Nothing);
    }
}
