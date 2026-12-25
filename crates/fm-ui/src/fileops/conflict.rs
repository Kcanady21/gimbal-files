// SPDX-License-Identifier: GPL-3.0-or-later
//! The conflict menu as a pure state machine.
//!
//! `fm-core`'s [`Decisions`] already knows how to answer one item, how to
//! answer every remaining one, and when the run is cancelled. This wraps it
//! with the dialog's order and the "Apply this decision to all files" rule so
//! the flow can be tested without a display.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use fm_core::fileops::{Action, Conflict, Decision, Decisions, ItemKey, Plan, Step};

/// One dialog's worth of information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictQuestion {
    /// The unique item key used to record the answer. For a restore this is
    /// its trash URI, so two versions of one original path differ.
    pub item: ItemKey,
    /// The destination the dialog names, kept separately from the key.
    pub destination: Option<PathBuf>,
    /// Just the name, for the dialog's title.
    pub name: String,
    /// 1-based position in the plan's order.
    pub position: usize,
    /// How many conflicts need a decision in this plan.
    pub total: usize,
    /// The checkbox is only useful when more than one conflict remains.
    pub apply_all: bool,
    /// Why Replace isn't offered, when it isn't.
    pub no_replace: Option<String>,
    /// What to say when it's another item of the job that will be there.
    pub another: Option<String>,
}

impl ConflictQuestion {
    /// The dialog's title and text.
    pub fn text(&self) -> (String, String) {
        let (title, why) = match &self.another {
            Some(another) => (format!("More than one “{}”", self.name), another.as_str()),
            None => (
                format!("“{}” already exists", self.name),
                "A file or folder with this name already exists in the target folder.",
            ),
        };
        let mut body = format!("{why} ({} of {})", self.position, self.total);
        if let Some(why) = &self.no_replace {
            body.push_str(&format!("\n\n{why}"));
        }
        (title, body)
    }
}

/// A question about a place that earlier items of the job go to as well.
#[derive(Debug, Clone)]
struct Shared {
    step: Step,
    /// The earlier items, in the job's order.
    earlier: Vec<Step>,
}

impl Shared {
    /// The earlier item that will be there when this one's turn comes: one
    /// without a question goes there, and so does one answered Replace.
    fn taken_by(&self, decisions: &Decisions) -> Option<&Step> {
        self.earlier.iter().rfind(|step| {
            step.conflict.is_none()
                || step
                    .decision_key()
                    .is_some_and(|key| decisions.decision_for(&key) == Some(Decision::Replace))
        })
    }

    /// Whose name it is, and what Replace does with the two. An administrator's
    /// folder has no Trash, and its Replace asks again.
    fn sentence(&self, other: &Step, admin: bool) -> String {
        let (doing, trashed) = match self.step.action {
            Action::Move => ("moving", "puts the other in the Trash"),
            Action::Copy => ("copying", "puts the other copy in the Trash"),
            Action::Extract => ("extracting", "puts the other copy in the Trash"),
            _ => ("restoring", "puts the other back in the Trash"),
        };
        let mut text = format!("Another item you're {doing} has this name too.");
        let deleted = self
            .step
            .trash
            .as_ref()
            .and_then(|trash| trash.deleted_at());
        let kept = match (&self.step.source, &other.source) {
            (Some(mine), Some(theirs)) => format!("from “{}”", telling_folder(mine, theirs)),
            _ if deleted.is_some() => format!("deleted {}", crate::trash::date_text(deleted)),
            _ => return text,
        };
        text.push_str(&format!(" Replace keeps the one {kept}"));
        if !admin {
            text.push_str(&format!(" and {trashed}"));
        }
        text.push('.');
        text
    }
}

/// As much of the end of `mine`'s folder as tells it from `theirs`: `two`, or
/// `b/src` beside `a/src`.
fn telling_folder(mine: &Path, theirs: &Path) -> String {
    let parts = |path: &Path| -> Vec<PathBuf> {
        let folder = path.parent().unwrap_or(Path::new("/"));
        folder
            .components()
            .map(|part| part.as_os_str().into())
            .collect()
    };
    let (mine, theirs) = (parts(mine), parts(theirs));
    let same = std::iter::zip(mine.iter().rev(), theirs.iter().rev())
        .take_while(|(mine, theirs)| mine == theirs)
        .count();
    let told: PathBuf = mine[mine.len().saturating_sub(same + 1)..].iter().collect();
    told.display().to_string()
}

/// The sentence for a target that holds the item itself, or `None` when
/// Replace may be offered.
fn no_replace(step: &Step) -> Option<String> {
    if step.conflict != Some(Conflict::TargetHoldsSource) {
        return None;
    }
    let name = step.target.as_deref()?.file_name()?.to_string_lossy();
    let kind = match &step.source {
        Some(source) if source.is_dir() => "folder",
        _ => "file",
    };
    let what = match step.action {
        Action::Move => format!("{kind} you're moving"),
        Action::Copy => format!("{kind} you're copying"),
        _ => "archive you're extracting".to_string(),
    };
    Some(format!(
        "“{name}” holds the {what}, so it can't be replaced."
    ))
}

/// A `Decisions` value plus the dialog's progress through it.
#[derive(Debug, Clone)]
pub struct ConflictFlow {
    decisions: Decisions,
    total: usize,
    answered: usize,
    /// An administrator plan asks again before replacing an existing target.
    admin: bool,
    /// The human-readable destination for each key. It never replaces the key.
    destinations: Vec<(ItemKey, Option<PathBuf>)>,
    /// The items whose target can't be replaced, and why.
    no_replace: Vec<(ItemKey, String)>,
    /// The items that another one of the job may be in the way of.
    shared: Vec<(ItemKey, Shared)>,
}

impl ConflictFlow {
    pub fn from_plan(plan: &Plan) -> Self {
        let mut destinations = Vec::new();
        let mut keys = Vec::new();
        let mut refused = Vec::new();
        let mut shared = Vec::new();
        // The items that go to each place, so far.
        let mut going: HashMap<&Path, Vec<&Step>> = HashMap::new();
        for step in plan.steps() {
            let asks = step.conflict.is_some_and(Conflict::needs_decision);
            if !asks && step.conflict.is_some() {
                continue;
            }
            let earlier = step
                .target
                .as_deref()
                .map(|to| going.entry(to).or_default());
            if asks
                && let Some(key) = step.decision_key()
                && !keys.contains(&key)
            {
                keys.push(key.clone());
                refused.extend(no_replace(step).map(|why| (key.clone(), why)));
                if let Some(earlier) = earlier.as_ref().filter(|earlier| !earlier.is_empty()) {
                    let earlier = earlier.iter().map(|step| (*step).clone()).collect();
                    let step = step.clone();
                    shared.push((key.clone(), Shared { step, earlier }));
                }
                destinations.push((key, step.target.clone()));
            }
            if let Some(earlier) = earlier {
                earlier.push(step);
            }
        }
        Self {
            decisions: Decisions::new(keys),
            total: destinations.len(),
            answered: 0,
            admin: plan.is_admin(),
            destinations,
            no_replace: refused,
            shared,
        }
    }

    pub fn is_admin(&self) -> bool {
        self.admin
    }

    /// For tests and for a plan the UI has already turned into path items.
    #[cfg(test)]
    pub fn from_items(items: impl IntoIterator<Item = PathBuf>) -> Self {
        let pairs: Vec<(ItemKey, Option<PathBuf>)> = items
            .into_iter()
            .map(|path| (ItemKey::Path(path.clone()), Some(path)))
            .collect();
        Self::from_pairs(pairs)
    }

    #[cfg(test)]
    fn from_pairs(items: impl IntoIterator<Item = (ItemKey, Option<PathBuf>)>) -> Self {
        let mut unique = Vec::new();
        for (key, destination) in items {
            if !unique.iter().any(|(seen, _)| seen == &key) {
                unique.push((key, destination));
            }
        }
        let keys: Vec<ItemKey> = unique.iter().map(|(key, _)| key.clone()).collect();
        Self {
            total: unique.len(),
            decisions: Decisions::new(keys),
            answered: 0,
            admin: false,
            destinations: unique,
            no_replace: Vec::new(),
            shared: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn total(&self) -> usize {
        self.total
    }

    fn destination(&self, item: &ItemKey) -> Option<PathBuf> {
        self.destinations
            .iter()
            .find(|(key, _)| key == item)
            .and_then(|(_, destination)| destination.clone())
    }

    /// The dialog to show now, or `None` when the flow is finished.
    pub fn question(&self) -> Option<ConflictQuestion> {
        let item = self.decisions.next_unanswered()?.clone();
        let destination = self.destination(&item);
        let name = destination
            .as_deref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| item.display_name());
        let no_replace = self
            .no_replace
            .iter()
            .find(|(key, _)| *key == item)
            .map(|(_, why)| why.clone());
        let another = self
            .shared
            .iter()
            .find(|(key, _)| *key == item)
            .and_then(|(_, shared)| {
                let other = shared.taken_by(&self.decisions)?;
                Some(shared.sentence(other, self.admin))
            });
        Some(ConflictQuestion {
            item,
            destination,
            name,
            position: self.answered + 1,
            total: self.total,
            apply_all: self.total > 1,
            no_replace,
            another,
        })
    }

    /// Record one answer and return the next question, if any.
    ///
    /// `apply_to_all` follows `Decisions::answer`: earlier, different answers
    /// stay, and every conflict with no answer gets this one. `Cancel` ends
    /// the questions and makes the whole run run nothing.
    pub fn answer(
        &mut self,
        item: &ItemKey,
        decision: Decision,
        apply_to_all: bool,
    ) -> Option<ConflictQuestion> {
        self.decisions.answer(item, decision, apply_to_all);
        if decision == Decision::Cancel || apply_to_all || self.decisions.is_complete() {
            self.answered = self.total;
        } else {
            self.answered += 1;
        }
        self.question()
    }

    pub fn decisions(&self) -> Decisions {
        self.decisions.clone()
    }

    #[cfg(test)]
    pub fn cancelled(&self) -> bool {
        self.decisions.is_cancelled()
    }

    #[cfg(test)]
    pub fn is_complete(&self) -> bool {
        self.decisions.is_complete()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<PathBuf> {
        ["a.txt", "b.txt", "c.txt"]
            .iter()
            .map(PathBuf::from)
            .collect()
    }

    #[test]
    fn three_conflicts_are_answered_one_by_one() {
        let mut flow = ConflictFlow::from_items(items());
        assert_eq!(flow.total(), 3);
        let first = flow.question().unwrap();
        assert_eq!(first.name, "a.txt");
        assert_eq!((first.position, first.total), (1, 3));
        assert!(first.apply_all);

        let second = flow.answer(&first.item, Decision::Skip, false).unwrap();
        assert_eq!(second.name, "b.txt");
        assert_eq!(second.position, 2);
        assert_eq!(
            flow.decisions().decision_for(&first.item),
            Some(Decision::Skip)
        );

        let third = flow
            .answer(&second.item, Decision::KeepBoth, false)
            .unwrap();
        assert_eq!(third.name, "c.txt");
        assert_eq!(third.position, 3);
        assert!(flow.answer(&third.item, Decision::Replace, false).is_none());
        assert!(flow.is_complete());
        assert!(!flow.cancelled());
        assert_eq!(
            flow.decisions().decision_for(&ItemKey::path("b.txt")),
            Some(Decision::KeepBoth)
        );
        assert_eq!(
            flow.decisions().decision_for(&ItemKey::path("c.txt")),
            Some(Decision::Replace)
        );
    }

    #[test]
    fn apply_to_all_partway_answers_the_rest_but_keeps_earlier_answers() {
        let mut flow = ConflictFlow::from_items(items());
        let first = flow.question().unwrap();
        assert_eq!(
            flow.answer(&first.item, Decision::Skip, false)
                .unwrap()
                .name,
            "b.txt"
        );
        let second = flow.question().unwrap();
        assert!(
            flow.answer(&second.item, Decision::KeepBoth, true)
                .is_none()
        );
        let decisions = flow.decisions();
        assert_eq!(
            decisions.decision_for(&ItemKey::path("a.txt")),
            Some(Decision::Skip)
        );
        assert_eq!(
            decisions.decision_for(&ItemKey::path("b.txt")),
            Some(Decision::KeepBoth)
        );
        assert_eq!(
            decisions.decision_for(&ItemKey::path("c.txt")),
            Some(Decision::KeepBoth)
        );
        assert!(flow.is_complete());
    }

    #[test]
    fn a_target_that_holds_the_item_cant_be_replaced_and_says_why() {
        let root = PathBuf::from(format!("/tmp/gimbal-conflict-{}", std::process::id()));
        std::fs::create_dir_all(root.join("Project/Project")).unwrap();
        std::fs::write(root.join("Project/a.txt"), "a").unwrap();
        std::fs::write(root.join("a.txt"), "old").unwrap();
        let plan = fm_core::fileops::FileOperations::new().plan(&fm_core::fileops::Request::Move {
            paths: vec![root.join("Project/Project"), root.join("Project/a.txt")],
            to: root.clone(),
            scope: fm_core::admin::Scope::User,
            target_scope: fm_core::admin::Scope::User,
        });
        let mut flow = ConflictFlow::from_plan(&plan);
        std::fs::remove_dir_all(&root).unwrap();
        let first = flow.question().unwrap();
        assert_eq!(
            first.no_replace.as_deref(),
            Some("“Project” holds the folder you're moving, so it can't be replaced.")
        );
        let second = flow.answer(&first.item, Decision::Skip, false).unwrap();
        assert_eq!(second.no_replace, None);
    }

    /// A plan for moving or copying `name` from each folder of `from` to `to`,
    /// which holds one too when `there` says so.
    fn plan_of(name: &str, from: &[&str], there: bool, is_move: bool) -> Plan {
        static NUMBER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let number = NUMBER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/gimbal-same-{}-{number}", std::process::id()));
        let to = root.join("to");
        std::fs::create_dir_all(&to).unwrap();
        let paths: Vec<PathBuf> = from.iter().map(|from| root.join(from).join(name)).collect();
        for path in paths.iter().chain(there.then_some(&to.join(name))) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "text").unwrap();
        }
        let (scope, target_scope) = (fm_core::admin::Scope::User, fm_core::admin::Scope::User);
        let request = match is_move {
            true => fm_core::fileops::Request::Move {
                paths,
                to,
                scope,
                target_scope,
            },
            false => fm_core::fileops::Request::Copy {
                paths,
                to,
                scope,
                target_scope,
                helper: false,
            },
        };
        let plan = fm_core::fileops::FileOperations::new().plan(&request);
        std::fs::remove_dir_all(&root).unwrap();
        plan
    }

    #[test]
    fn two_picked_items_with_one_name_say_so() {
        for (is_move, body) in [
            (
                true,
                "Another item you're moving has this name too. Replace keeps the one from “two” \
                 and puts the other in the Trash. (1 of 1)",
            ),
            (
                false,
                "Another item you're copying has this name too. Replace keeps the one from “two” \
                 and puts the other copy in the Trash. (1 of 1)",
            ),
        ] {
            let plan = plan_of("a.txt", &["one", "two"], false, is_move);
            assert_eq!(plan.steps()[1].conflict, Some(Conflict::AnotherItem));
            let question = ConflictFlow::from_plan(&plan).question().unwrap();
            let (title, text) = question.text();
            assert_eq!(title, "More than one “a.txt”");
            assert_eq!(text, body);
        }
    }

    /// With one there before, the first question is about that one, and the
    /// second depends on the answer: only a Replace puts the first item there.
    #[test]
    fn the_question_follows_the_answers_before_it() {
        let plan = plan_of("a.txt", &["one", "two", "three"], true, true);
        for answer in [Decision::Skip, Decision::KeepBoth, Decision::Replace] {
            let mut flow = ConflictFlow::from_plan(&plan);
            let first = flow.question().unwrap();
            assert_eq!(first.text().0, "“a.txt” already exists");
            assert_eq!(first.another, None);
            let second = flow.answer(&first.item, answer, false).unwrap();
            assert_eq!(second.another.is_some(), answer == Decision::Replace);
            let third = flow.answer(&second.item, Decision::Skip, false).unwrap();
            assert_eq!(third.another.is_some(), answer == Decision::Replace);
            if let Some(another) = third.another {
                assert!(another.contains("the one from “three”"), "{another}");
            }
        }
    }

    #[test]
    fn two_versions_from_the_trash_are_told_apart_by_their_date() {
        let step = |uri: &str, deleted_at: i64| Step {
            action: Action::Restore,
            source: None,
            target: Some("/h/a.txt".into()),
            conflict: Some(Conflict::AnotherItem),
            keep_both: false,
            trash: Some(fm_core::fileops::TrashIdentity::new(
                fm_core::fileops::TrashUri::parse(uri).unwrap(),
                Some("/h/a.txt".into()),
                Some(deleted_at),
                None,
            )),
        };
        let shared = Shared {
            step: step("trash:///a.2.txt", 1_793_000_000),
            earlier: Vec::new(),
        };
        let date = crate::trash::date_text(Some(1_793_000_000));
        assert_eq!(
            shared.sentence(&step("trash:///a.txt", 1_792_000_000), false),
            format!(
                "Another item you're restoring has this name too. Replace keeps the one deleted \
                 {date} and puts the other back in the Trash."
            )
        );
    }

    #[test]
    fn folders_with_one_name_are_told_apart() {
        let told = |mine: &str, theirs: &str| telling_folder(Path::new(mine), Path::new(theirs));
        assert_eq!(told("/x/two/a.txt", "/x/one/a.txt"), "two");
        assert_eq!(told("/x/b/src/a.rs", "/x/a/src/a.rs"), "b/src");
        assert_eq!(told("/x/src/a.rs", "/x/b/src/a.rs"), "x/src");
        assert_eq!(told("/a.txt", "/x/a.txt"), "/");
        assert_eq!(told("/x/a.txt", "/a.txt"), "x");
    }

    #[test]
    fn cancel_runs_nothing_and_ends_the_questions() {
        let mut flow = ConflictFlow::from_items(items());
        let first = flow.question().unwrap();
        assert!(flow.answer(&first.item, Decision::Cancel, false).is_none());
        assert!(flow.cancelled());
        assert!(flow.is_complete());
        assert!(flow.decisions().is_cancelled());
    }

    #[test]
    fn a_single_conflict_has_no_apply_to_all_checkbox() {
        let mut flow = ConflictFlow::from_items([PathBuf::from("only.txt")]);
        let question = flow.question().unwrap();
        assert!(!question.apply_all);
        assert_eq!((question.position, question.total), (1, 1));
        assert!(
            flow.answer(&question.item, Decision::KeepBoth, false)
                .is_none()
        );
    }

    #[test]
    fn two_trashed_versions_of_one_original_ask_two_questions() {
        let first =
            ItemKey::trash(fm_core::fileops::TrashUri::parse("trash:///first.txt").unwrap());
        let second =
            ItemKey::trash(fm_core::fileops::TrashUri::parse("trash:///second.txt").unwrap());
        let destination = Some(PathBuf::from("/home/k/same.txt"));
        let mut flow = ConflictFlow::from_pairs([
            (first.clone(), destination.clone()),
            (second.clone(), destination.clone()),
        ]);

        let question = flow.question().unwrap();
        assert_eq!(question.name, "same.txt");
        assert_eq!((question.position, question.total), (1, 2));
        assert_eq!(question.destination, destination);

        let next = flow.answer(&question.item, Decision::Skip, false).unwrap();
        assert_eq!(next.name, "same.txt");
        assert_eq!((next.position, next.total), (2, 2));
        assert_eq!(next.item, second);
        assert_eq!(flow.decisions().decision_for(&first), Some(Decision::Skip));
        assert_eq!(flow.decisions().decision_for(&second), None);
        assert!(flow.answer(&next.item, Decision::KeepBoth, false).is_none());
    }
}
