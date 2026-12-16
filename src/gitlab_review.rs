//! Native GitLab draft reviews, with durable write intents and remote receipts.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use crate::{
    comments::{Comment, DiffSide},
    gitlab::{DiffRefs, GitLab, MergeRequest, User},
    gitlab_comments::{Discussion, DiscussionReply},
    hex,
    state::Review,
    store::{SavedSession, SessionLock, now_millis},
    ui::display_path,
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Publication {
    pub user_id: Option<u64>,
    pub comments: BTreeMap<String, RemoteComment>,
    pub attempt: Option<ReviewAttempt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) draft: Option<SubmissionDraft>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SubmissionDraft {
    pub(crate) summary: String,
    pub(crate) decision: ReviewDecision,
}

impl Publication {
    pub(crate) fn uncertain(&self) -> bool {
        self.comments.values().any(|receipt| receipt.uncertain)
            || self
                .attempt
                .as_ref()
                .is_some_and(|attempt| attempt.publishing || attempt.summary_uncertain)
    }

    pub fn pending_decision(&self) -> bool {
        self.attempt
            .as_ref()
            .is_some_and(|attempt| attempt.feedback_published)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    #[default]
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewDecision {
    pub fn label(self) -> &'static str {
        match self {
            Self::Comment => "Comment",
            Self::Approve => "Approve",
            Self::RequestChanges => "Request changes",
        }
    }

    pub(crate) fn next(self) -> Self {
        match self {
            Self::Comment => Self::Approve,
            Self::Approve => Self::RequestChanges,
            Self::RequestChanges => Self::Comment,
        }
    }

    fn publish_body(self) -> Value {
        match self {
            Self::Comment => json!({"reviewer_state": "reviewed"}),
            // Approval is a separate, SHA-guarded write. Keep the existing review state
            // until that write succeeds.
            Self::Approve => json!({}),
            Self::RequestChanges => json!({"reviewer_state": "requested_changes"}),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteComment {
    pub marker: String,
    pub note: String,
    pub position: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staged_position: Option<Value>,
    pub draft_id: Option<u64>,
    pub note_id: Option<u64>,
    pub discussion_id: Option<String>,
    pub uncertain: bool,
    #[serde(default)]
    pub in_reply_to_discussion_id: Option<String>,
}

impl RemoteComment {
    fn matches(&self, draft: &DraftNote) -> bool {
        draft.matches(
            &self.note,
            self.staged_position.as_ref().unwrap_or(&self.position),
            self.in_reply_to_discussion_id.as_deref(),
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewAttempt {
    pub id: String,
    pub summary: String,
    pub comment_ids: Vec<String>,
    pub publishing: bool,
    #[serde(default)]
    pub summary_draft_id: Option<u64>,
    #[serde(default)]
    pub summary_uncertain: bool,
    #[serde(default)]
    pub decision: ReviewDecision,
    #[serde(default)]
    pub feedback_published: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reviewed_mr: Option<MergeRequest>,
}

impl ReviewAttempt {
    fn marker(&self) -> String {
        format!("<!-- review-batch:{} -->", self.id)
    }

    fn note(&self) -> String {
        format!("{}\n\n{}", self.summary, self.marker())
    }
}

#[derive(Clone, Debug, PartialEq)]
struct PreparedNote {
    id: String,
    marker: String,
    note: String,
    position: Value,
    in_reply_to_discussion_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubmissionPreview {
    pub summary: String,
    pub comment_ids: Vec<String>,
    pub external_drafts: usize,
    pub decision: ReviewDecision,
    pub kind: SubmissionKind,
    pub(crate) mr_changed: bool,
    user_id: u64,
    refs: DiffRefs,
    notes: Vec<PreparedNote>,
    foreign: Vec<DraftNote>,
}

const DEFAULT_SUMMARY: &str = "Review completed.";

impl SubmissionPreview {
    pub(crate) fn unpositioned_comments(&self) -> usize {
        self.notes
            .iter()
            .filter(|note| note.position.is_null() && note.in_reply_to_discussion_id.is_none())
            .count()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmissionKind {
    Feedback,
    Approval,
    PendingApproval,
}

pub enum SubmissionCheck {
    Ready(SubmissionPreview),
    Published(String),
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct DraftNote {
    id: u64,
    note: String,
    #[serde(default)]
    position: Option<Value>,
    #[serde(default)]
    discussion_id: Option<String>,
}

impl DraftNote {
    fn matches(&self, note: &str, position: &Value, discussion_id: Option<&str>) -> bool {
        self.note == note
            && if let Some(id) = discussion_id {
                self.discussion_id.as_deref() == Some(id)
            } else {
                self.discussion_id.is_none()
                    && if position.is_null() {
                        self.position
                            .as_ref()
                            .is_none_or(|actual| actual["head_sha"].is_null())
                    } else {
                        self.position
                            .as_ref()
                            .is_some_and(|actual| contains(actual, position))
                    }
            }
    }

    fn matches_created(&self, note: &str, position: &Value, discussion_id: Option<&str>) -> bool {
        const REFS: [&str; 3] = ["base_sha", "start_sha", "head_sha"];
        self.matches(note, position, discussion_id)
            // GitLab can relocate an inline note on creation. Pin its returned position
            // after the write so subsequent checks still detect edits to the staged draft.
            || (self.note == note
                && discussion_id.is_none()
                && self.discussion_id.is_none()
                && !position.is_null()
                && self.position.as_ref().is_some_and(|actual| {
                    actual["position_type"] == "text"
                        && REFS.iter().all(|key| actual[key].as_str().is_some())
                        && REFS.iter().any(|key| actual[key] != position[key])
                }))
    }
}

#[derive(Deserialize)]
struct DiffVersion {
    id: u64,
    base_commit_sha: String,
    head_commit_sha: String,
    start_commit_sha: String,
}

impl DiffVersion {
    fn refs(&self) -> DiffRefs {
        DiffRefs {
            base_sha: self.base_commit_sha.clone(),
            head_sha: self.head_commit_sha.clone(),
            start_sha: self.start_commit_sha.clone(),
        }
    }
}

#[derive(Deserialize)]
struct VersionDiffs {
    diffs: Vec<GitLabDiff>,
}

#[derive(Deserialize)]
struct GitLabDiff {
    old_path: String,
    new_path: String,
    #[serde(default)]
    diff: String,
}

pub fn pending_comments(review: &Review) -> impl Iterator<Item = &Comment> {
    review.comments.iter().filter(|comment| {
        review
            .gitlab
            .as_ref()
            .and_then(|gitlab| gitlab.publication.comments.get(&comment.id))
            .is_none_or(|receipt| receipt.note_id.is_none())
    })
}

pub fn pending_replies(review: &Review) -> impl Iterator<Item = &DiscussionReply> {
    review.gitlab.iter().flat_map(|gitlab| {
        gitlab.replies.iter().filter(|reply| {
            gitlab
                .publication
                .comments
                .get(&reply.id)
                .is_none_or(|receipt| receipt.note_id.is_none())
        })
    })
}

/// Acknowledgment is explicit: an uncertain write may already be visible on GitLab.
pub fn acknowledge_retry(review: &mut Review) {
    if let Some(gitlab) = &mut review.gitlab {
        if gitlab.publication.pending_decision() {
            gitlab.publication.attempt = None;
            return;
        }
        for receipt in gitlab.publication.comments.values_mut() {
            if receipt.uncertain {
                receipt.uncertain = false;
                receipt.draft_id = None;
                receipt.staged_position = None;
            }
        }
        if let Some(attempt) = &mut gitlab.publication.attempt {
            attempt.publishing = false;
            if attempt.summary_uncertain {
                attempt.summary_uncertain = false;
                attempt.summary_draft_id = None;
            }
        }
    }
}

impl GitLab {
    fn prepare_line_notes(&self, review: &Review) -> Result<Vec<PreparedNote>> {
        let context = review.gitlab.as_ref().expect("MR session");
        let endpoint = context.merge_request.endpoint();
        let saved_refs = context.merge_request.refs()?;
        let versions: Vec<DiffVersion> = if pending_comments(review)
            .any(|comment| !context.publication.comments.contains_key(&comment.id))
        {
            self.list(&format!("{endpoint}/versions?per_page=100"))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut cached_diffs = BTreeMap::new();
        let mut notes = Vec::new();
        for comment in pending_comments(review) {
            let anchor = &comment.anchor;
            let position = if let Some(receipt) = context.publication.comments.get(&comment.id) {
                receipt.position.clone()
            } else if let Some(version) = versions
                .iter()
                .filter(|version| {
                    version.base_commit_sha == anchor.base_id
                        && version.head_commit_sha == anchor.head_id
                })
                .min_by_key(|version| version.start_commit_sha != saved_refs.start_sha)
            {
                let diffs = cached_diffs.entry(version.id).or_insert_with(|| {
                    self.get::<VersionDiffs>(&format!("{endpoint}/versions/{}", version.id))
                        .map(|version| version.diffs)
                        .unwrap_or_default()
                });
                position(comment, &version.refs(), diffs).unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let body = if position.is_null() {
                let commit = match anchor.side {
                    DiffSide::Old => &anchor.base_id,
                    DiffSide::New => &anchor.head_id,
                };
                let source = anchor
                    .excerpt
                    .lines()
                    .map(|line| format!("\n    {line}"))
                    .collect::<String>();
                format!(
                    "{}\n\nOriginal source ({} side, commit {}):\n\n    {}:{}-{}{}",
                    comment.body,
                    anchor.side.label(),
                    display_path(commit),
                    display_path(&anchor.path),
                    anchor.start_line,
                    anchor.end_line,
                    source
                )
            } else {
                comment.body.clone()
            };
            let hash = blake3::hash(&serde_json::to_vec(&(&body, &position))?).to_hex();
            let marker = format!("<!-- review:{}:{} -->", comment.id, &hash[..16]);
            notes.push(PreparedNote {
                id: comment.id.clone(),
                note: format!("{body}\n\n{marker}"),
                marker,
                position,
                in_reply_to_discussion_id: None,
            });
        }
        Ok(notes)
    }

    pub fn preview_submission(
        &self,
        saved: &mut SavedSession,
        lock: &SessionLock,
        summary: &str,
        decision: ReviewDecision,
    ) -> Result<SubmissionCheck> {
        let context = saved
            .review
            .gitlab
            .as_ref()
            .context("Open a GitLab MR to submit a review")?;
        let user: User = self.get("user")?;
        ensure!(
            context.publication.user_id.is_none_or(|id| id == user.id),
            "This submission belongs to another GitLab account; authenticate as that account or start a new review session"
        );
        let endpoint = context.merge_request.endpoint();
        if context.publication.pending_decision() {
            return self.check_published_feedback(saved, lock, user.id, false);
        }
        let drafts: Vec<DraftNote> = self.list(&format!("{endpoint}/draft_notes?per_page=100"))?;
        let gitlab = saved.review.gitlab.as_mut().expect("MR session");
        self.load_discussions(gitlab, &saved.review.comparison, &saved.review.changes)?;
        gitlab.publication.user_id = Some(user.id);
        let reconciled = reconcile(
            &mut gitlab.publication,
            &drafts,
            &gitlab.discussions,
            user.id,
        );
        lock.save(saved)?;
        if reconciled? {
            if saved
                .review
                .gitlab
                .as_ref()
                .expect("MR session")
                .publication
                .pending_decision()
            {
                return self.check_published_feedback(saved, lock, user.id, false);
            }
            return Ok(SubmissionCheck::Published(
                "The previous review was published successfully.".into(),
            ));
        }
        let context = saved.review.gitlab.as_ref().expect("MR session");
        ensure!(
            !context
                .publication
                .attempt
                .as_ref()
                .is_some_and(|attempt| attempt.publishing),
            "Previous publication has an uncertain outcome. Recheck with Ctrl-s; after verifying the MR on GitLab, use X to acknowledge a retry"
        );
        ensure!(
            !context
                .publication
                .attempt
                .as_ref()
                .is_some_and(|attempt| attempt.summary_uncertain),
            "The summary write has an uncertain outcome. Recheck with Ctrl-s; after verifying the MR on GitLab, use X to acknowledge a retry"
        );
        let reviewed = context
            .publication
            .attempt
            .as_ref()
            .filter(|attempt| decision == ReviewDecision::Approve && attempt.decision == decision)
            .and_then(|attempt| attempt.reviewed_mr.as_ref())
            .unwrap_or(&context.merge_request);
        let current = self.fetch_open_mr(reviewed.iid)?;
        let mr_changed = !current.same_version(reviewed).unwrap_or(false);
        if decision == ReviewDecision::Approve && !mr_changed {
            let state = self.approval_state(&endpoint)?;
            ensure!(
                state.approved(user.id) || state.user_can_approve != Some(false),
                "GitLab does not allow this account to approve the MR. Choose another review decision."
            );
        }
        let mut notes = self.prepare_line_notes(&saved.review)?;
        for reply in pending_replies(&saved.review) {
            ensure!(
                context
                    .discussions
                    .iter()
                    .any(|discussion| discussion.id == reply.discussion_id
                        && discussion.comments().next().is_some()),
                "The reply's GitLab thread is unavailable; reload comments before submitting"
            );
            let hash =
                blake3::hash(&serde_json::to_vec(&(&reply.body, &reply.discussion_id))?).to_hex();
            let marker = format!("<!-- review:{}:{} -->", reply.id, &hash[..16]);
            notes.push(PreparedNote {
                id: reply.id.clone(),
                note: format!("{}\n\n{marker}", reply.body),
                marker,
                position: Value::Null,
                in_reply_to_discussion_id: Some(reply.discussion_id.clone()),
            });
        }
        for note in &notes {
            if let Some(receipt) = context.publication.comments.get(&note.id) {
                ensure!(
                    receipt.note == note.note
                        && receipt.position == note.position
                        && receipt.in_reply_to_discussion_id == note.in_reply_to_discussion_id,
                    "A staged comment changed locally; restore its original text or reconcile it on GitLab"
                );
                ensure!(
                    !receipt.uncertain,
                    "A comment write has an uncertain outcome. Recheck with Ctrl-s; after verifying the MR on GitLab, use X to acknowledge a retry"
                );
            }
        }
        let mut foreign: Vec<_> = drafts
            .into_iter()
            .filter(|draft| {
                !context
                    .publication
                    .comments
                    .values()
                    .any(|receipt| receipt.draft_id == Some(draft.id))
                    && context
                        .publication
                        .attempt
                        .as_ref()
                        .is_none_or(|attempt| attempt.summary_draft_id != Some(draft.id))
            })
            .collect();
        foreign.sort_by_key(|draft| draft.id);
        let summary = summary.trim();
        let has_summary = !summary.is_empty();
        ensure!(
            !notes.is_empty()
                || !foreign.is_empty()
                || has_summary
                || decision != ReviewDecision::Comment,
            "Write a summary, add feedback, or choose a review decision."
        );
        let staged_summary = context
            .publication
            .attempt
            .as_ref()
            .filter(|attempt| attempt.summary_draft_id.is_some());
        let kind = if decision == ReviewDecision::Approve
            && !has_summary
            && notes.is_empty()
            && foreign.is_empty()
            && staged_summary.is_none()
        {
            ensure!(
                !mr_changed,
                "The MR changed since this review. Refresh to approve its new version, or add feedback to publish without approval."
            );
            SubmissionKind::Approval
        } else {
            SubmissionKind::Feedback
        };
        let summary = if !has_summary && kind == SubmissionKind::Feedback {
            DEFAULT_SUMMARY.to_owned()
        } else {
            summary.to_owned()
        };
        ensure!(
            staged_summary.is_none_or(|attempt| attempt.summary == summary),
            "The summary is already staged on GitLab; restore its original text before continuing"
        );
        Ok(SubmissionCheck::Ready(SubmissionPreview {
            summary,
            comment_ids: notes.iter().map(|note| note.id.clone()).collect(),
            external_drafts: foreign.len(),
            decision,
            kind,
            mr_changed,
            user_id: user.id,
            refs: reviewed.refs()?.clone(),
            notes,
            foreign,
        }))
    }

    pub fn submit_review(
        &self,
        saved: &mut SavedSession,
        lock: &SessionLock,
        approved: &SubmissionPreview,
    ) -> Result<String> {
        let mut current =
            match self.preview_submission(saved, lock, &approved.summary, approved.decision)? {
                SubmissionCheck::Ready(preview) => preview,
                SubmissionCheck::Published(message) => return Ok(message),
            };
        let mr_changed = current.mr_changed;
        // A new MR version alone does not invalidate the confirmed feedback.
        current.mr_changed = approved.mr_changed;
        ensure!(
            &current == approved,
            "Pending comments or GitLab drafts changed; preview the review again before publishing"
        );
        if approved.kind == SubmissionKind::PendingApproval {
            return Self::publication_message(self.check_published_feedback(
                saved,
                lock,
                approved.user_id,
                true,
            )?);
        }
        let context = saved.review.gitlab.as_ref().expect("MR session");
        if approved.kind == SubmissionKind::Approval {
            // The approval state itself lets a retry reconcile an uncertain response.
            self.approve_reviewed_version(&context.merge_request, approved.user_id)?;
            let publication = &mut saved
                .review
                .gitlab
                .as_mut()
                .expect("MR session")
                .publication;
            publication.draft = None;
            publication.attempt = None;
            lock.save(saved)?;
            return Ok("MR approved.".into());
        }
        let endpoint = context.merge_request.endpoint();
        let mut attempt = context
            .publication
            .attempt
            .clone()
            .unwrap_or(ReviewAttempt {
                id: blake3::hash(&serde_json::to_vec(&(
                    &saved.repository,
                    &saved.id,
                    now_millis()?,
                    &approved.comment_ids,
                ))?)
                .to_hex()[..32]
                    .to_owned(),
                summary: approved.summary.clone(),
                comment_ids: approved.comment_ids.clone(),
                publishing: false,
                summary_draft_id: None,
                summary_uncertain: false,
                decision: approved.decision,
                feedback_published: false,
                reviewed_mr: None,
            });
        attempt.summary.clone_from(&approved.summary);
        attempt.comment_ids.clone_from(&approved.comment_ids);
        if attempt.decision != approved.decision || attempt.reviewed_mr.is_none() {
            attempt.reviewed_mr = Some(context.merge_request.clone());
            attempt.decision = approved.decision;
        }
        saved
            .review
            .gitlab
            .as_mut()
            .expect("MR session")
            .publication
            .attempt = Some(attempt.clone());
        lock.save(saved)?;
        for note in &approved.notes {
            let publication = &mut saved
                .review
                .gitlab
                .as_mut()
                .expect("MR session")
                .publication;
            if publication
                .comments
                .get(&note.id)
                .is_some_and(|receipt| receipt.draft_id.is_some())
            {
                continue;
            }
            publication.comments.insert(
                note.id.clone(),
                RemoteComment {
                    marker: note.marker.clone(),
                    note: note.note.clone(),
                    position: note.position.clone(),
                    staged_position: None,
                    draft_id: None,
                    note_id: None,
                    discussion_id: None,
                    uncertain: true,
                    in_reply_to_discussion_id: note.in_reply_to_discussion_id.clone(),
                },
            );
            // Persist the intent before sending a mutation; failed responses require reconciliation.
            lock.save(saved)?;
            let mut body = json!({"note":note.note});
            if let Some(id) = &note.in_reply_to_discussion_id {
                body["in_reply_to_discussion_id"] = json!(id);
            } else if !note.position.is_null() {
                body["position"] = note.position.clone();
            }
            let output = self.api(
                "POST",
                &format!("{endpoint}/draft_notes"),
                Some(&body),
                false,
            )?;
            let draft: DraftNote =
                serde_json::from_slice(&output).context("decoding the created GitLab draft")?;
            ensure!(
                draft.matches_created(
                    &note.note,
                    &note.position,
                    note.in_reply_to_discussion_id.as_deref()
                ),
                "GitLab returned a different draft; recheck before continuing"
            );
            let receipt = saved
                .review
                .gitlab
                .as_mut()
                .expect("MR session")
                .publication
                .comments
                .get_mut(&note.id)
                .expect("write intent is saved");
            receipt.draft_id = Some(draft.id);
            if !receipt.position.is_null() {
                receipt.staged_position = draft.position;
            }
            receipt.uncertain = false;
            lock.save(saved)?;
        }
        if attempt.summary_draft_id.is_none() {
            // A regular draft summary works with both older and current bulk-publish APIs.
            attempt.summary_uncertain = true;
            saved
                .review
                .gitlab
                .as_mut()
                .expect("MR session")
                .publication
                .attempt = Some(attempt.clone());
            lock.save(saved)?;
            let body = json!({"note":attempt.note()});
            let output = self.api(
                "POST",
                &format!("{endpoint}/draft_notes"),
                Some(&body),
                false,
            )?;
            let draft: DraftNote =
                serde_json::from_slice(&output).context("decoding the GitLab summary draft")?;
            ensure!(
                draft.note == attempt.note(),
                "GitLab returned a different summary draft; recheck before continuing"
            );
            attempt.summary_draft_id = Some(draft.id);
            attempt.summary_uncertain = false;
            saved
                .review
                .gitlab
                .as_mut()
                .expect("MR session")
                .publication
                .attempt = Some(attempt.clone());
            lock.save(saved)?;
        }
        let drafts: Vec<DraftNote> = self.list(&format!("{endpoint}/draft_notes?per_page=100"))?;
        let publication = &saved
            .review
            .gitlab
            .as_ref()
            .expect("MR session")
            .publication;
        let mut foreign = Vec::new();
        for draft in &drafts {
            if let Some(receipt) = publication
                .comments
                .values()
                .find(|receipt| receipt.draft_id == Some(draft.id))
            {
                ensure!(
                    receipt.matches(draft),
                    "A staged GitLab comment changed; preview again before publishing"
                );
            } else if attempt.summary_draft_id == Some(draft.id) {
                ensure!(
                    draft.note == attempt.note(),
                    "The GitLab summary draft changed; preview again before publishing"
                );
            } else {
                foreign.push(draft.clone());
            }
        }
        foreign.sort_by_key(|draft| draft.id);
        ensure!(
            foreign == approved.foreign
                && drafts
                    .iter()
                    .any(|draft| Some(draft.id) == attempt.summary_draft_id)
                && approved.notes.iter().all(|note| publication
                    .comments
                    .get(&note.id)
                    .is_some_and(|receipt| drafts
                        .iter()
                        .any(|draft| Some(draft.id) == receipt.draft_id))),
            "GitLab drafts changed while preparing the review; preview again to confirm all pending drafts"
        );
        let reviewed = attempt.reviewed_mr.as_ref().expect("reviewed MR");
        let user: User = self.get("user")?;
        ensure!(
            user.id == approved.user_id,
            "GitLab account changed before publication. Switch back to the account that staged the drafts."
        );
        let latest = self.fetch_open_mr(reviewed.iid)?;
        let mr_changed = mr_changed || !latest.same_version(reviewed).unwrap_or(false);
        attempt.publishing = true;
        saved
            .review
            .gitlab
            .as_mut()
            .expect("MR session")
            .publication
            .attempt = Some(attempt.clone());
        lock.save(saved)?;
        let decision = if approved.decision == ReviewDecision::Approve && mr_changed {
            ReviewDecision::Comment
        } else {
            approved.decision
        };
        let body = decision.publish_body();
        self.api(
            "POST",
            &format!("{endpoint}/draft_notes/bulk_publish"),
            Some(&body),
            false,
        )?;
        let gitlab = saved.review.gitlab.as_mut().expect("MR session");
        self.load_discussions(gitlab, &saved.review.comparison, &saved.review.changes)?;
        let result = reconcile(
            &mut gitlab.publication,
            &[],
            &gitlab.discussions,
            approved.user_id,
        );
        lock.save(saved)?;
        ensure!(
            result?,
            "GitLab accepted the review; its published notes are not visible yet. Recheck with Ctrl-s before retrying"
        );
        if approved.decision == ReviewDecision::Approve && mr_changed {
            Self::clear_attempt(saved, lock)?;
            return Ok("Feedback published. The MR changed, so approval was skipped.".into());
        }
        if approved.decision != ReviewDecision::Comment {
            return Self::publication_message(self.check_published_feedback(
                saved,
                lock,
                approved.user_id,
                true,
            )?);
        }
        let warning = if mr_changed {
            " · MR changed since review"
        } else {
            ""
        };
        Ok(format!(
            "Review published · {} comments{warning}",
            approved.notes.len()
        ))
    }

    fn publication_message(check: SubmissionCheck) -> Result<String> {
        match check {
            SubmissionCheck::Published(message) => Ok(message),
            SubmissionCheck::Ready(_) => {
                anyhow::bail!("Review published. Recheck the pending approval with Ctrl-s.")
            }
        }
    }

    fn check_published_feedback(
        &self,
        saved: &mut SavedSession,
        lock: &SessionLock,
        user_id: u64,
        confirm_approval: bool,
    ) -> Result<SubmissionCheck> {
        let context = saved.review.gitlab.as_ref().expect("MR session");
        let attempt = context
            .publication
            .attempt
            .as_ref()
            .filter(|attempt| attempt.feedback_published)
            .context("The review's published feedback checkpoint is missing")?;
        let reviewed = attempt
            .reviewed_mr
            .as_ref()
            .unwrap_or(&context.merge_request);
        let endpoint = reviewed.endpoint();
        let message = if attempt.decision == ReviewDecision::RequestChanges {
            let reviewers = self
                .reviewers(&endpoint)
                .context("Feedback published. Ctrl-s rechecks the requested changes")?;
            if reviewers.iter().any(|reviewer| {
                reviewer.user.id == user_id && reviewer.state == "requested_changes"
            }) {
                "Review published · Changes requested"
            } else {
                "Feedback published. GitLab did not record the change request; check the MR in GitLab."
            }
        } else if !self
            .fetch_open_mr(reviewed.iid)
            .context("Review feedback was published. Check the MR to verify the decision")?
            .same_version(reviewed)
            .unwrap_or(false)
        {
            "Feedback published. The MR changed, so approval was skipped."
        } else if confirm_approval {
            self.approve_reviewed_version(reviewed, user_id)
                .context("Feedback was published. Ctrl-s rechecks the pending approval")?;
            "Review published · MR approved"
        } else {
            let status = self
                .approval_state(&endpoint)
                .context("Feedback published. Ctrl-s rechecks the approval")?;
            if !status.approved(user_id) {
                ensure!(
                    status.user_can_approve != Some(false),
                    "Feedback published, but this account cannot approve. Check GitLab, or press X to clear the pending decision."
                );
                return Ok(SubmissionCheck::Ready(SubmissionPreview {
                    summary: attempt.summary.clone(),
                    comment_ids: Vec::new(),
                    external_drafts: 0,
                    decision: ReviewDecision::Approve,
                    kind: SubmissionKind::PendingApproval,
                    mr_changed: false,
                    user_id,
                    refs: reviewed.refs()?.clone(),
                    notes: Vec::new(),
                    foreign: Vec::new(),
                }));
            }
            "Review published · MR approved"
        };
        Self::clear_attempt(saved, lock)?;
        Ok(SubmissionCheck::Published(message.into()))
    }

    fn approve_reviewed_version(&self, reviewed: &MergeRequest, user_id: u64) -> Result<()> {
        let user: User = self.get("user")?;
        ensure!(user.id == user_id, "GitLab account changed before approval");
        let endpoint = reviewed.endpoint();
        let status = self.approval_state(&endpoint)?;
        ensure!(
            self.merge_request(reviewed.iid)?.same_version(reviewed)?,
            "The MR changed before approval. Refresh and review the latest version."
        );
        if status.approved(user_id) {
            return Ok(());
        }
        ensure!(
            status.user_can_approve != Some(false),
            "GitLab does not allow this account to approve the MR."
        );
        self.api(
            "POST",
            &format!("{endpoint}/approve"),
            Some(&json!({"sha":reviewed.refs()?.head_sha})),
            false,
        )
        .context("GitLab did not confirm the approval. Ctrl-s rechecks it before retrying")?;
        ensure!(
            self.approval_state(&endpoint)?.approved(user_id),
            "GitLab has not confirmed the approval. Press Ctrl-s to recheck."
        );
        Ok(())
    }

    fn clear_attempt(saved: &mut SavedSession, lock: &SessionLock) -> Result<()> {
        let attempt = &mut saved
            .review
            .gitlab
            .as_mut()
            .expect("MR session")
            .publication
            .attempt;
        if attempt.take().is_some() {
            lock.save(saved)?;
        }
        Ok(())
    }
}

fn reconcile(
    publication: &mut Publication,
    drafts: &[DraftNote],
    discussions: &[Discussion],
    user_id: u64,
) -> Result<bool> {
    for receipt in publication.comments.values_mut() {
        if receipt.note_id.is_some() {
            continue;
        }
        if let Some((discussion, note)) = discussions.iter().find_map(|discussion| {
            discussion
                .notes
                .iter()
                .find(|note| {
                    !note.system
                        && note.author.id == user_id
                        && note.body.contains(&receipt.marker)
                        && receipt
                            .in_reply_to_discussion_id
                            .as_ref()
                            .is_none_or(|id| id == &discussion.id)
                })
                .map(|note| (discussion, note))
        }) {
            receipt.note_id = Some(note.id);
            receipt.discussion_id = Some(discussion.id.clone());
            receipt.draft_id = None;
            receipt.uncertain = false;
        } else {
            let matches: Vec<_> = drafts
                .iter()
                .filter(|draft| draft.note.contains(&receipt.marker))
                .collect();
            ensure!(
                matches.len() <= 1,
                "Multiple matching GitLab drafts exist; inspect the MR before publishing"
            );
            if let Some(draft) = matches.first() {
                ensure!(
                    receipt.matches(draft)
                        || (receipt.draft_id.is_none()
                            && draft.matches_created(
                                &receipt.note,
                                &receipt.position,
                                receipt.in_reply_to_discussion_id.as_deref()
                            )),
                    "A GitLab draft was edited outside Review; inspect it before publishing"
                );
                receipt.draft_id = Some(draft.id);
                if !receipt.position.is_null() {
                    receipt.staged_position.clone_from(&draft.position);
                }
                receipt.uncertain = false;
            } else if receipt.draft_id.is_some() {
                receipt.uncertain = true;
            }
        }
    }
    if let Some(attempt) = &publication.attempt
        && discussions
            .iter()
            .flat_map(|discussion| &discussion.notes)
            .any(|note| {
                !note.system && note.author.id == user_id && note.body.contains(&attempt.marker())
            })
    {
        ensure!(
            attempt.comment_ids.iter().all(|id| publication
                .comments
                .get(id)
                .is_some_and(|receipt| receipt.note_id.is_some())),
            "The review summary was published but some comment receipts are missing; inspect the MR before retrying"
        );
        if publication.draft.as_ref().is_some_and(|draft| {
            let summary = draft.summary.trim();
            draft.decision == attempt.decision
                && (summary == attempt.summary
                    || (summary.is_empty() && attempt.summary == DEFAULT_SUMMARY))
        }) {
            publication.draft = None;
        }
        if attempt.decision == ReviewDecision::Comment {
            publication.attempt = None;
        } else {
            let attempt = publication.attempt.as_mut().expect("published attempt");
            attempt.publishing = false;
            attempt.summary_uncertain = false;
            attempt.summary_draft_id = None;
            attempt.feedback_published = true;
        }
        return Ok(true);
    }
    if let Some(attempt) = &mut publication.attempt {
        let matches: Vec<_> = drafts
            .iter()
            .filter(|draft| draft.note.contains(&attempt.marker()))
            .collect();
        ensure!(
            matches.len() <= 1,
            "Multiple matching summary drafts exist; inspect the MR before publishing"
        );
        if let Some(draft) = matches.first() {
            ensure!(
                draft.note == attempt.note(),
                "The GitLab summary draft was edited outside Review; inspect it before publishing"
            );
            attempt.summary_draft_id = Some(draft.id);
            attempt.summary_uncertain = false;
        } else if attempt.summary_draft_id.is_some() {
            attempt.summary_uncertain = true;
        }
    }
    Ok(false)
}

fn contains(actual: &Value, expected: &Value) -> bool {
    if let Some(expected) = expected.as_object() {
        expected.iter().all(|(key, value)| {
            actual
                .get(key)
                .is_some_and(|actual| contains(actual, value))
        })
    } else {
        actual == expected
    }
}

struct DiffLine<'a> {
    old_pos: usize,
    new_pos: usize,
    old_line: Option<usize>,
    new_line: Option<usize>,
    added: bool,
    text: &'a str,
}

impl DiffLine<'_> {
    fn numbers(&self, position: &mut Value) {
        if let Some(old) = self.old_line {
            position["old_line"] = json!(old);
        }
        if let Some(new) = self.new_line {
            position["new_line"] = json!(new);
        }
    }

    fn endpoint(&self, path: &str) -> Value {
        let hash = hex::encode(&Sha1::digest(path.as_bytes()));
        let mut value = json!({
            "line_code": format!("{hash}_{}_{}", self.old_pos, self.new_pos),
            "type": if self.added { "new" } else { "old" },
        });
        self.numbers(&mut value);
        value
    }
}

fn position(comment: &Comment, refs: &DiffRefs, diffs: &[GitLabDiff]) -> Result<Value> {
    let anchor = &comment.anchor;
    let diff = diffs
        .iter()
        .find(|diff| match anchor.side {
            DiffSide::Old => diff.old_path == anchor.path,
            DiffSide::New => diff.new_path == anchor.path,
        })
        .context("File is absent from GitLab's diff")?;
    let mut old = 0;
    let mut new = 0;
    let mut in_hunk = false;
    let mut selected = BTreeMap::new();
    for line in diff.diff.lines() {
        if let Some(header) = line.strip_prefix("@@ -") {
            let (old_range, rest) = header
                .split_once(" +")
                .context("Invalid GitLab diff hunk")?;
            old = old_range
                .split(',')
                .next()
                .context("Missing old hunk position")?
                .parse::<usize>()?;
            new = rest
                .split_whitespace()
                .next()
                .context("Missing new hunk position")?
                .split(',')
                .next()
                .context("Missing new hunk position")?
                .parse::<usize>()?;
            in_hunk = true;
            continue;
        }
        if !in_hunk || line.starts_with('\\') {
            continue;
        }
        let prefix = line.as_bytes().first().copied();
        ensure!(
            matches!(prefix, Some(b' ' | b'+' | b'-')),
            "Invalid source line in GitLab diff"
        );
        let source = DiffLine {
            old_pos: old,
            new_pos: new,
            old_line: (prefix != Some(b'+')).then_some(old),
            new_line: (prefix != Some(b'-')).then_some(new),
            added: prefix == Some(b'+'),
            text: &line[1..],
        };
        let number = match anchor.side {
            DiffSide::Old => source.old_line,
            DiffSide::New => source.new_line,
        };
        if let Some(number) = number
            && (anchor.start_line..=anchor.end_line).contains(&number)
        {
            selected.insert(number, source);
        }
        if prefix != Some(b'+') {
            old += 1;
        }
        if prefix != Some(b'-') {
            new += 1;
        }
    }
    let lines = (anchor.start_line..=anchor.end_line)
        .map(|number| {
            selected.get(&number).with_context(|| {
                format!("Line {number} is outside GitLab's diff; choose a changed or context line")
            })
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        lines
            .iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n")
            == anchor.excerpt,
        "GitLab's source differs from the comment's recorded excerpt"
    );
    let first = lines.first().context("Comment has an empty source range")?;
    let last = lines.last().expect("nonempty source range");
    let mut position = json!({"position_type":"text","base_sha":refs.base_sha,"head_sha":refs.head_sha,"start_sha":refs.start_sha,"old_path":diff.old_path,"new_path":diff.new_path});
    last.numbers(&mut position);
    if lines.len() > 1 {
        let path = if diff.new_path.is_empty() {
            &diff.old_path
        } else {
            &diff.new_path
        };
        position["line_range"] = json!({"start":first.endpoint(path),"end":last.endpoint(path)});
    }
    Ok(position)
}
