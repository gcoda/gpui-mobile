//! Diffing for the editable Java keeps in step with the focused GPUI field.
//!
//! Keyboards decide what backspace, autocorrect and capitalization mean by reading the
//! text around the caret, so the hidden `EditText` holds the field's real text. Java
//! reports its whole state after each batch of edits; this module turns two successive
//! states into edits on GPUI's input handler. All offsets are UTF-16 code units, which
//! Java strings and GPUI's `InputHandler` share.

use std::ops::Range;

/// What a masked GPUI field returns in place of each UTF-16 unit of its text.
const MASK_CHAR: char = '•';

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FieldState {
    pub text: String,
    pub selection: Range<usize>,
    pub composing: Option<Range<usize>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Edit {
    /// Replace `range` of the old text and end up with plain, committed text.
    Replace { range: Range<usize>, text: String },
    /// Replace `range` with composing text. `selection` is relative to `text`.
    Mark {
        range: Range<usize>,
        text: String,
        selection: Range<usize>,
    },
    /// Keep the composing text as committed text.
    Unmark,
}

fn is_high_surrogate(unit: u16) -> bool {
    (0xD800..0xDC00).contains(&unit)
}

fn is_low_surrogate(unit: u16) -> bool {
    (0xDC00..0xE000).contains(&unit)
}

fn slice(units: &[u16], range: Range<usize>) -> String {
    String::from_utf16_lossy(&units[range])
}

/// The range of `old` that changed and the range of `new` that took its place.
///
/// A plain prefix/suffix diff is ambiguous when the inserted text shares characters with
/// what follows it ("pactor " typed before "pact"). Keyboards leave the caret at the end
/// of an edit, so the unchanged tail is taken as what follows `caret` when that verifies.
fn changed_ranges(old: &[u16], new: &[u16], caret: usize) -> (Range<usize>, Range<usize>) {
    let mut suffix = new.len().saturating_sub(caret);
    if suffix > old.len() || old[old.len() - suffix..] != new[new.len() - suffix..] {
        suffix = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
    }
    // Never cut a surrogate pair: two emoji often differ in one half only.
    if suffix > 0 && is_low_surrogate(new[new.len() - suffix]) {
        suffix -= 1;
    }
    let mut prefix = old
        .iter()
        .zip(new)
        .take_while(|(a, b)| a == b)
        .count()
        .min(old.len() - suffix)
        .min(new.len() - suffix);
    if prefix > 0 && is_high_surrogate(new[prefix - 1]) {
        prefix -= 1;
    }
    (prefix..old.len() - suffix, prefix..new.len() - suffix)
}

/// The edits that take a handler holding `old` to `new`. The caller sets the selection
/// afterwards if the edits did not already leave it in place.
pub(crate) fn plan_edits(old: &FieldState, new: &FieldState) -> Vec<Edit> {
    let old_units: Vec<u16> = old.text.encode_utf16().collect();
    let new_units: Vec<u16> = new.text.encode_utf16().collect();
    let caret = new.selection.end.min(new_units.len());
    let (removed, inserted) = changed_ranges(&old_units, &new_units, caret);
    let text_changed = !removed.is_empty() || !inserted.is_empty();
    let composing = new
        .composing
        .clone()
        .filter(|range| range.start < range.end && range.end <= new_units.len());

    let mut edits = Vec::new();
    let Some(composing) = composing else {
        if text_changed {
            edits.push(Edit::Replace {
                range: removed,
                text: slice(&new_units, inserted),
            });
        }
        if old.composing.is_some() {
            edits.push(Edit::Unmark);
        }
        return edits;
    };

    if !text_changed && old.composing.as_ref() == Some(&composing) {
        return edits;
    }
    let inside =
        !text_changed || (inserted.start >= composing.start && inserted.end <= composing.end);
    // With the change inside the composing word, one marked edit covers it. Otherwise the
    // keyboard also committed text elsewhere (the previous word and a space, say): make
    // the plain text right first, then mark the new word, whose offsets now line up.
    let replaced = if inside {
        // Everything after the composing word is unchanged, so it ends at the same
        // distance from the end of both texts.
        composing.start..old_units.len() - (new_units.len() - composing.end)
    } else {
        edits.push(Edit::Replace {
            range: removed,
            text: slice(&new_units, inserted),
        });
        if old.composing.is_some() {
            edits.push(Edit::Unmark);
        }
        composing.clone()
    };
    let relative = |offset: usize| {
        offset
            .clamp(composing.start, composing.end)
            .saturating_sub(composing.start)
    };
    edits.push(Edit::Mark {
        range: replaced,
        text: slice(&new_units, composing.clone()),
        selection: relative(new.selection.start)..relative(new.selection.end),
    });
    edits
}

/// The text `new` inserted into `old`, if it removed nothing.
pub(crate) fn pure_insertion(old: &FieldState, new: &FieldState) -> Option<String> {
    let old_units: Vec<u16> = old.text.encode_utf16().collect();
    let new_units: Vec<u16> = new.text.encode_utf16().collect();
    let caret = new.selection.end.min(new_units.len());
    let (removed, inserted) = changed_ranges(&old_units, &new_units, caret);
    (removed.is_empty() && !inserted.is_empty()).then(|| slice(&new_units, inserted))
}

/// For clients that only take appended text and backspaces: how many characters to delete
/// from the end of `old`, and what to type after that.
pub(crate) fn tail_rewrite(old: &str, new: &str) -> (usize, String) {
    let prefix: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    (old[prefix..].chars().count(), new[prefix..].to_owned())
}

/// Whether Java's text stands for the same content as the GPUI field's.
///
/// A masked field never reveals its text, only one bullet per UTF-16 unit, so for it the
/// lengths are all there is to compare. Treating the bullets as a difference would restart
/// the keyboard, and drop keys in flight, on every letter of a password.
pub(crate) fn same_content(field: &str, java: &str) -> bool {
    field == java
        || (!field.is_empty()
            && field.chars().all(|c| c == MASK_CHAR)
            && field.chars().count() == java.encode_utf16().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(text: &str, caret: usize) -> FieldState {
        FieldState {
            text: text.into(),
            selection: caret..caret,
            composing: None,
        }
    }

    fn composing(text: &str, caret: usize, range: Range<usize>) -> FieldState {
        FieldState {
            composing: Some(range),
            ..state(text, caret)
        }
    }

    fn splice(text: &str, range: &Range<usize>, with: &str) -> String {
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.splice(range.clone(), with.encode_utf16());
        String::from_utf16(&units).expect("an edit split a surrogate pair")
    }

    /// Plan, then replay the edits and check they reproduce the new state.
    fn check(old: &FieldState, new: &FieldState) -> Vec<Edit> {
        let edits = plan_edits(old, new);
        let mut text = old.text.clone();
        let mut marked = old.composing.clone();
        for edit in &edits {
            match edit {
                Edit::Replace { range, text: with } => text = splice(&text, range, with),
                Edit::Mark {
                    range, text: with, ..
                } => {
                    text = splice(&text, range, with);
                    marked = Some(range.start..range.start + with.encode_utf16().count());
                }
                Edit::Unmark => marked = None,
            }
        }
        assert_eq!(text, new.text);
        assert_eq!(marked, new.composing);
        edits
    }

    #[test]
    fn composing_a_word_marks_only_that_word() {
        let edits = check(
            &composing("Hello wor", 9, 6..9),
            &composing("Hello worl", 10, 6..10),
        );
        assert_eq!(
            edits,
            [Edit::Mark {
                range: 6..9,
                text: "worl".into(),
                selection: 4..4
            }]
        );
        // Backspace inside the composing word.
        check(
            &composing("Hello worl", 10, 6..10),
            &composing("Hello wor", 9, 6..9),
        );
        // First letter in an empty field.
        check(&state("", 0), &composing("H", 1, 0..1));
    }

    #[test]
    fn autocorrect_on_space_replaces_the_word() {
        check(&composing("I saw teh", 9, 6..9), &state("I saw the ", 10));
    }

    #[test]
    fn committing_unchanged_text_only_unmarks() {
        assert_eq!(
            check(&composing("hello", 5, 0..5), &state("hello", 5)),
            [Edit::Unmark]
        );
    }

    #[test]
    fn commit_and_new_composition_in_one_batch() {
        let edits = check(&composing("Hello", 5, 0..5), &composing("Hello w", 7, 6..7));
        assert_eq!(edits.len(), 3);
        check(
            &composing("say helo", 8, 4..8),
            &composing("say hello w", 11, 10..11),
        );
    }

    #[test]
    fn tap_to_correct_marks_an_existing_word_then_replaces_it() {
        let tapped = composing("the coldeat winter", 8, 4..11);
        let edits = check(&state("the coldeat winter", 8), &tapped);
        assert_eq!(
            edits,
            [Edit::Mark {
                range: 4..11,
                text: "coldeat".into(),
                selection: 4..4
            }]
        );
        check(&tapped, &state("the coldest winter", 11));
    }

    #[test]
    fn insertion_that_repeats_the_following_text_is_placed_at_the_caret() {
        assert_eq!(
            check(&state("pact", 0), &state("pactor pact", 7)),
            [Edit::Replace {
                range: 0..0,
                text: "pactor ".into()
            }]
        );
    }

    #[test]
    fn emoji_are_replaced_whole() {
        // 😀 and 😁 share the high surrogate; 😀 (D83D DE00) and 🨀 (D83E DE00) the low one.
        check(&state("a😀b", 3), &state("a😁b", 3));
        check(&state("a😀b", 3), &state("a🨀b", 3));
        check(&state("a😀b", 3), &state("a🨀b", 0));
        check(&state("😀😀", 4), &state("😀", 2));
        check(&state("😀", 2), &composing("😀hi", 4, 2..4));
    }

    #[test]
    fn deletions_on_both_sides_and_moves() {
        check(&state("abcdef", 3), &state("adef", 1));
        check(&state("abcdef", 3), &state("abc", 3));
        check(&state("abcdef", 6), &state("", 0));
        assert!(check(&state("abc", 3), &state("abc", 1)).is_empty());
        // Nothing to redo when only the caret moves within a composition.
        assert!(check(&composing("abc", 3, 0..3), &composing("abc", 1, 0..3)).is_empty());
    }

    #[test]
    fn masked_fields_match_by_length() {
        assert!(same_content("••••", "a1😀"));
        assert!(!same_content("•••", "a1"));
        assert!(same_content("•••", "••x"));
        assert!(!same_content("", "a"));
        assert!(!same_content("abc", "abd"));
    }

    #[test]
    fn stray_insertions_and_legacy_rewrites() {
        assert_eq!(
            pure_insertion(&state("hello", 5), &state("hellox", 6)).as_deref(),
            Some("x")
        );
        assert_eq!(pure_insertion(&state("teh", 3), &state("the ", 4)), None);
        assert_eq!(tail_rewrite("teh", "the "), (2, "he ".into()));
        assert_eq!(tail_rewrite("a😀", "a"), (1, String::new()));
    }
}
