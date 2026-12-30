//! The third outcome: the platform may have taken the request.
//!
//! Every provider in this workspace publishes over a request/response transport,
//! and a transport can lose the *answer* after the request was written. From the
//! client's side that failure is indistinguishable from one where nothing was
//! written — so reporting it as `Failed` invites a retry that creates a second
//! post, and reporting it as success claims a post nobody has seen.
//!
//! Both mistakes shipped once: Bluesky's `createRecord` used a server-generated
//! record key and called a lost response retryable, and Instagram's
//! `media_publish` rendered a lost response as "could not be sent". This type is
//! the shared answer. It is deliberately not an error and not a success:
//!
//! * it names the platform and the operation, so a surface can say what happened;
//! * it carries every id that may now exist on the platform (`candidates`);
//! * it says *how to find out* ([`Reconciliation`]) rather than telling the
//!   caller to guess or retry.
//!
//! A provider that reports [`Unconfirmed`] is promising two things: the request
//! was actually written (or may have been), and the ids it names are the ones a
//! read-back would find it under. Nothing is invented: a provider that cannot
//! name a candidate does not report `Unconfirmed`, it reports a failure.

use std::fmt;

use serde::{Deserialize, Serialize};

/// The platform a request was sent to.
///
/// Stated as data so log lines, dashboards and reconciliation tooling agree on
/// one spelling instead of one per provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    /// Bluesky, over the AT Protocol.
    Bluesky,
    /// Instagram, over the Meta Graph API.
    Instagram,
    /// Threads, over the Meta Graph API.
    Threads,
    /// Facebook Pages, over the Meta Graph API.
    Meta,
    /// X.
    X,
    /// TikTok.
    TikTok,
    /// YouTube.
    YouTube,
    /// LinkedIn, over the versioned Posts API.
    LinkedIn,
}

impl Platform {
    /// The stable machine spelling, for JSON and log fields.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bluesky => "bluesky",
            Self::Instagram => "instagram",
            Self::Threads => "threads",
            Self::Meta => "meta",
            Self::X => "x",
            Self::TikTok => "tiktok",
            Self::YouTube => "youtube",
            Self::LinkedIn => "linkedin",
        }
    }

    /// The spelling a person reads.
    pub fn label(self) -> &'static str {
        match self {
            Self::Bluesky => "Bluesky",
            Self::Instagram => "Instagram",
            Self::Threads => "Threads",
            Self::Meta => "Facebook",
            Self::X => "X",
            Self::TikTok => "TikTok",
            Self::YouTube => "YouTube",
            Self::LinkedIn => "LinkedIn",
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

/// The platform call whose outcome is unknown.
///
/// Named after the operations themselves, because that is what a reconciliation
/// query has to be written against. Every platform that can lose an answer has
/// a variant here: a provider that cannot name its operation cannot honestly
/// report [`Unconfirmed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    /// `com.atproto.repo.createRecord`.
    CreateRecord,
    /// `POST /<ig-user-id>/media_publish`.
    PublishContainer,
    /// `POST /2/tweets`.
    CreatePost,
    /// `videos.insert` — the resumable upload session that may have completed.
    UploadVideo,
    /// `POST /rest/posts` — LinkedIn's versioned Posts API.
    CreateLinkedInPost,
    /// `POST /v2/post/publish/video/init/` — a TikTok Direct Post.
    ///
    /// The init call creates the publish container (`publish_id`); the bytes
    /// are uploaded to the returned `upload_url` and TikTok then processes and
    /// publishes the video. A lost answer after init is reconciled by reading
    /// the publish status back.
    PublishVideo,
    /// `POST /v2/post/publish/video/upload/` — a TikTok inbox draft.
    ///
    /// Nothing is published: the draft is delivered to the creator's TikTok
    /// inbox and finished by hand in the app.
    UploadDraft,
}

impl Operation {
    /// The stable machine spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CreateRecord => "create_record",
            Self::PublishContainer => "publish_container",
            Self::CreatePost => "create_post",
            Self::UploadVideo => "upload_video",
            Self::CreateLinkedInPost => "create_linkedin_post",
            Self::PublishVideo => "publish_video",
            Self::UploadDraft => "upload_draft",
        }
    }

    /// The platform's own name for the call.
    pub fn label(self) -> &'static str {
        match self {
            Self::CreateRecord => "createRecord",
            Self::PublishContainer => "media_publish",
            Self::CreatePost => "POST /2/tweets",
            Self::UploadVideo => "videos.insert",
            Self::CreateLinkedInPost => "POST /rest/posts",
            Self::PublishVideo => "POST /v2/post/publish/video/init/",
            Self::UploadDraft => "POST /v2/post/publish/video/upload/",
        }
    }
}

impl fmt::Display for Operation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

/// What kind of id a [`Candidate`] is, and therefore how to look it up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    /// An AT-URI (`at://<did>/<collection>/<rkey>`).
    AtUri,
    /// A Meta media container id.
    ContainerId,
    /// An X post id.
    PostId,
    /// A YouTube video id.
    VideoId,
    /// A LinkedIn post URN (`urn:li:share:…` / `urn:li:ugcPost:…`).
    PostUrn,
    /// A TikTok `publish_id` — the handle a lost init/upload answer is
    /// reconciled against through `POST /v2/post/publish/status/fetch/`.
    PublishId,
}

impl CandidateKind {
    /// The stable machine spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AtUri => "at_uri",
            Self::ContainerId => "container_id",
            Self::PostId => "post_id",
            Self::VideoId => "video_id",
            Self::PostUrn => "post_urn",
            Self::PublishId => "publish_id",
        }
    }
}

/// An id that may now exist on the platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    /// The id itself.
    pub id: String,
    /// What kind of id it is.
    pub kind: CandidateKind,
}

impl Candidate {
    /// An AT-URI that may hold the record.
    pub fn at_uri(uri: impl Into<String>) -> Self {
        Self {
            id: uri.into(),
            kind: CandidateKind::AtUri,
        }
    }

    /// A media container that may have produced a post.
    pub fn container(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: CandidateKind::ContainerId,
        }
    }

    /// An X post id.
    pub fn post(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: CandidateKind::PostId,
        }
    }

    /// A YouTube video id.
    pub fn video(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: CandidateKind::VideoId,
        }
    }

    /// A LinkedIn post URN.
    pub fn urn(urn: impl Into<String>) -> Self {
        Self {
            id: urn.into(),
            kind: CandidateKind::PostUrn,
        }
    }

    /// A TikTok publish id whose status settles whether the post landed.
    pub fn publish_id(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: CandidateKind::PublishId,
        }
    }
}

/// How to find out whether the request landed.
///
/// A URL or an operation name, not a sentence asking the caller to invent a
/// check: reconciliation is the one step that must not be guesswork.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reconciliation {
    /// Read the record at this AT-URI. Present means the write landed.
    ReadRecord {
        /// The AT-URI the request named.
        uri: String,
    },
    /// Read this container's status. `PUBLISHED` means it produced a post.
    ReadContainerStatus {
        /// The container id.
        container_id: String,
        /// The concrete `GET` to make.
        url: String,
    },
    /// Read this post back by id. Present means the write landed.
    ReadPost {
        /// The post id.
        post_id: String,
        /// The concrete `GET` to make.
        url: String,
    },
    /// Read this video resource back by id.
    ReadVideo {
        /// The video id.
        video_id: String,
        /// The concrete `GET` to make.
        url: String,
    },
    /// Read a TikTok publish's status back by `publish_id`.
    ///
    /// TikTok's Content Posting API has no `GET` for a publish: the read-back
    /// is a `POST /v2/post/publish/status/fetch/` carrying the `publish_id`.
    /// `url` is the endpoint; the body is `{"publish_id": "<id>"}`.
    ReadPublishStatus {
        /// The `publish_id` the init call returned.
        publish_id: String,
        /// The concrete endpoint to `POST` to.
        url: String,
    },
    /// The platform offers no readback this client may use, so a human has to
    /// look.
    ///
    /// LinkedIn's personal-profile readback is the case this exists for:
    /// `r_member_social` is closed, so a lost `POST /rest/posts` answer cannot
    /// be resolved by the client at all. Naming the URL a person should open is
    /// the honest answer — better than `Unknown` with no next step, and far
    /// better than a blind retry that double-posts.
    ManualVerification {
        /// The page a person opens to check.
        url: String,
        /// Why the client cannot check it itself.
        reason: String,
    },
}

impl Reconciliation {
    /// A one-line description of the check, for a surface or a log line.
    pub fn describe(&self) -> String {
        match self {
            Self::ReadRecord { uri } => {
                format!("a `com.atproto.repo.getRecord` for {uri}")
            }
            Self::ReadContainerStatus { url, .. } => format!("a `GET {url}`"),
            Self::ReadPost { url, .. } => format!("a `GET {url}`"),
            Self::ReadVideo { url, .. } => format!("a `GET {url}`"),
            Self::ReadPublishStatus { url, .. } => format!("a `POST {url}`"),
            Self::ManualVerification { url, reason } => {
                format!("a manual check at {url} ({reason})")
            }
        }
    }

    /// Whether a person has to resolve this one.
    pub fn is_manual(&self) -> bool {
        matches!(self, Self::ManualVerification { .. })
    }
}

/// A request that may have been accepted, with the ids needed to find out.
///
/// Construct one only when the request was written and the answer was not
/// received — not for a request that was never sent, and not for one the
/// platform explicitly refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unconfirmed {
    /// Which platform.
    pub platform: Platform,
    /// Which call.
    pub operation: Operation,
    /// Every id that may now exist. At least one, or the outcome is not this
    /// type.
    pub candidates: Vec<Candidate>,
    /// How to check.
    pub reconciliation: Reconciliation,
    /// What happened, in the provider's own words.
    pub detail: String,
}

impl Unconfirmed {
    /// Build one. The caller is asserting the request may have landed.
    ///
    /// # Panics
    ///
    /// Panics when `candidates` is empty. The invariant is documented on the
    /// type and it is load-bearing: an `Unconfirmed` with no candidate id tells
    /// a caller to reconcile against nothing, which is indistinguishable from
    /// "retry blindly" — the exact defect this type exists to prevent. A
    /// provider that cannot name a candidate must report a failure instead.
    /// [`try_new`](Self::try_new) is the non-panicking form for a provider that
    /// wants to handle it.
    pub fn new(
        platform: Platform,
        operation: Operation,
        candidates: Vec<Candidate>,
        reconciliation: Reconciliation,
        detail: impl Into<String>,
    ) -> Self {
        Self::try_new(platform, operation, candidates, reconciliation, detail)
            .expect("an Unconfirmed must name at least one candidate id")
    }

    /// Build one, or `None` when no candidate id was named.
    ///
    /// The non-panicking form of [`new`](Self::new): a provider that discovers
    /// it has no id to reconcile against gets `None` and reports a failure.
    pub fn try_new(
        platform: Platform,
        operation: Operation,
        candidates: Vec<Candidate>,
        reconciliation: Reconciliation,
        detail: impl Into<String>,
    ) -> Option<Self> {
        if candidates.is_empty() {
            return None;
        }
        Some(Self {
            platform,
            operation,
            candidates,
            reconciliation,
            detail: detail.into(),
        })
    }

    /// The ids a reconciliation query would look for.
    pub fn candidate_ids(&self) -> impl Iterator<Item = &str> {
        self.candidates
            .iter()
            .map(|candidate| candidate.id.as_str())
    }

    /// The first id that may exist on the platform.
    pub fn primary_candidate(&self) -> Option<&str> {
        self.candidates
            .first()
            .map(|candidate| candidate.id.as_str())
    }

    /// The container id, when the reconciliation is container-based.
    ///
    /// This is what a provider's "finish the publish you could not confirm" path
    /// keys off; an `Unconfirmed` about a record has no container.
    pub fn container_id(&self) -> Option<&str> {
        match &self.reconciliation {
            Reconciliation::ReadContainerStatus { container_id, .. } => Some(container_id),
            _ => None,
        }
    }

    /// Whether a person has to resolve this one.
    pub fn needs_manual_verification(&self) -> bool {
        self.reconciliation.is_manual()
    }

    /// The single sentence a surface should show instead of "failed".
    pub fn user_message(&self) -> String {
        format!(
            "{} {} may have been accepted and its answer was lost ({}). Nothing is being retried \
             automatically: verify with {}.",
            self.platform.label(),
            self.operation.label(),
            self.detail,
            self.reconciliation.describe()
        )
    }
}

impl fmt::Display for Unconfirmed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.user_message())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unconfirmed() -> Unconfirmed {
        Unconfirmed::new(
            Platform::Instagram,
            Operation::PublishContainer,
            vec![Candidate::container("container-1")],
            Reconciliation::ReadContainerStatus {
                container_id: "container-1".to_owned(),
                url: "https://graph.facebook.com/v26.0/container-1?fields=status_code".to_owned(),
            },
            "no answer came back",
        )
    }

    #[test]
    fn the_message_names_the_platform_the_operation_and_the_check() {
        let message = unconfirmed().user_message();
        assert!(message.contains("Instagram"), "{message}");
        assert!(message.contains("media_publish"), "{message}");
        assert!(
            message.contains("GET https://graph.facebook.com"),
            "the check must be a request, not an instruction to guess: {message}"
        );
        assert!(
            !message.contains("could not be sent"),
            "an unconfirmed publish may have arrived: {message}"
        );
    }

    #[test]
    fn a_container_outcome_exposes_its_container_id_and_a_record_outcome_does_not() {
        assert_eq!(unconfirmed().container_id(), Some("container-1"));

        let record = Unconfirmed::new(
            Platform::Bluesky,
            Operation::CreateRecord,
            vec![Candidate::at_uri(
                "at://did:plc:abc/app.bsky.feed.post/3kabc",
            )],
            Reconciliation::ReadRecord {
                uri: "at://did:plc:abc/app.bsky.feed.post/3kabc".to_owned(),
            },
            "the answer was lost",
        );
        assert_eq!(record.container_id(), None);
        assert_eq!(
            record.primary_candidate(),
            Some("at://did:plc:abc/app.bsky.feed.post/3kabc")
        );
        assert_eq!(record.candidate_ids().count(), 1);
    }

    #[test]
    fn platform_and_operation_spellings_are_stable() {
        assert_eq!(Platform::Bluesky.as_str(), "bluesky");
        assert_eq!(Platform::Instagram.as_str(), "instagram");
        assert_eq!(Platform::LinkedIn.as_str(), "linkedin");
        assert_eq!(Operation::CreateRecord.as_str(), "create_record");
        assert_eq!(Operation::PublishContainer.as_str(), "publish_container");
        assert_eq!(Operation::CreatePost.as_str(), "create_post");
        assert_eq!(Operation::UploadVideo.as_str(), "upload_video");
        assert_eq!(
            Operation::CreateLinkedInPost.as_str(),
            "create_linkedin_post"
        );
        assert_eq!(CandidateKind::PostId.as_str(), "post_id");
        assert_eq!(CandidateKind::VideoId.as_str(), "video_id");
        assert_eq!(CandidateKind::PostUrn.as_str(), "post_urn");
        assert_eq!(Operation::PublishVideo.as_str(), "publish_video");
        assert_eq!(Operation::UploadDraft.as_str(), "upload_draft");
        assert_eq!(CandidateKind::PublishId.as_str(), "publish_id");
    }

    /// The TikTok seam: a lost publish answer names the `publish_id` whose
    /// status settles it, and the reconciliation describes the `POST` to make.
    #[test]
    fn a_publish_status_reconciliation_names_the_publish_id_and_its_request() {
        let reconciliation = Reconciliation::ReadPublishStatus {
            publish_id: "v_pub_file_1".to_owned(),
            url: "https://open.tiktokapis.com/v2/post/publish/status/fetch/".to_owned(),
        };
        assert!(!reconciliation.is_manual());
        assert_eq!(
            reconciliation.describe(),
            "a `POST https://open.tiktokapis.com/v2/post/publish/status/fetch/`"
        );
        let unconfirmed = Unconfirmed::new(
            Platform::TikTok,
            Operation::PublishVideo,
            vec![Candidate::publish_id("v_pub_file_1")],
            reconciliation,
            "the answer was lost",
        );
        assert_eq!(unconfirmed.container_id(), None);
        assert_eq!(unconfirmed.primary_candidate(), Some("v_pub_file_1"));
        assert_eq!(unconfirmed.candidates[0].kind, CandidateKind::PublishId);
        let message = unconfirmed.user_message();
        assert!(message.contains("TikTok"), "{message}");
        assert!(
            message.contains("POST /v2/post/publish/video/init/"),
            "{message}"
        );
        assert!(message.contains("status/fetch"), "{message}");
        assert!(!message.contains("could not be sent"), "{message}");
    }

    /// `L-03`: the documented non-empty `candidates` invariant is enforced, not
    /// merely written down. An `Unconfirmed` with no id to look for is
    /// indistinguishable from "retry blindly".
    #[test]
    #[should_panic(expected = "at least one candidate id")]
    fn an_unconfirmed_with_no_candidate_panics() {
        let _ = Unconfirmed::new(
            Platform::X,
            Operation::CreatePost,
            Vec::new(),
            Reconciliation::ReadPost {
                post_id: "1".to_owned(),
                url: "https://api.x.com/2/tweets/1".to_owned(),
            },
            "the answer was lost",
        );
    }

    #[test]
    fn the_non_panicking_constructor_refuses_an_empty_candidate_set() {
        assert!(Unconfirmed::try_new(
            Platform::X,
            Operation::CreatePost,
            Vec::new(),
            Reconciliation::ReadPost {
                post_id: "1".to_owned(),
                url: "https://api.x.com/2/tweets/1".to_owned(),
            },
            "the answer was lost",
        )
        .is_none());

        let built = Unconfirmed::try_new(
            Platform::X,
            Operation::CreatePost,
            vec![Candidate::post("1")],
            Reconciliation::ReadPost {
                post_id: "1".to_owned(),
                url: "https://api.x.com/2/tweets/1".to_owned(),
            },
            "the answer was lost",
        )
        .expect("one candidate is enough");
        assert_eq!(built.primary_candidate(), Some("1"));
    }

    /// The LinkedIn seam: a platform with no client-side readback names the page
    /// a person should open, and says why.
    #[test]
    fn manual_verification_round_trips_and_says_why() {
        let reconciliation = Reconciliation::ManualVerification {
            url: "https://www.linkedin.com/in/me/recent-activity/all/".to_owned(),
            reason: "r_member_social is closed, so a personal-profile post cannot be read back"
                .to_owned(),
        };
        assert!(reconciliation.is_manual());
        let described = reconciliation.describe();
        assert!(described.contains("manual check"), "{described}");
        assert!(
            described.contains("https://www.linkedin.com/in/me/recent-activity/all/"),
            "{described}"
        );
        assert!(described.contains("r_member_social"), "{described}");

        let unconfirmed = Unconfirmed::new(
            Platform::LinkedIn,
            Operation::CreateLinkedInPost,
            vec![Candidate::urn("urn:li:share:7000000000000000000")],
            reconciliation,
            "the answer was lost",
        );
        assert!(unconfirmed.needs_manual_verification());
        assert_eq!(unconfirmed.container_id(), None);
        let message = unconfirmed.user_message();
        assert!(message.contains("LinkedIn"), "{message}");
        assert!(message.contains("POST /rest/posts"), "{message}");
        assert!(message.contains("manual check"), "{message}");
        assert!(
            !message.contains("could not be sent"),
            "an unconfirmed publish may have arrived: {message}"
        );
    }

    #[test]
    fn a_post_and_a_video_reconciliation_describe_their_own_request() {
        let post = Reconciliation::ReadPost {
            post_id: "1800000000000000001".to_owned(),
            url: "https://api.x.com/2/tweets/1800000000000000001".to_owned(),
        };
        assert_eq!(
            post.describe(),
            "a `GET https://api.x.com/2/tweets/1800000000000000001`"
        );
        assert!(!post.is_manual());

        let video = Reconciliation::ReadVideo {
            video_id: "dQw4w9WgXcQ".to_owned(),
            url: "https://www.googleapis.com/youtube/v3/videos?id=dQw4w9WgXcQ&part=id".to_owned(),
        };
        assert!(video.describe().contains("dQw4w9WgXcQ"));
        assert_eq!(Candidate::video("dQw4w9WgXcQ").kind, CandidateKind::VideoId);
        assert_eq!(
            Candidate::post("1800000000000000001").kind,
            CandidateKind::PostId
        );
        assert_eq!(
            Candidate::urn("urn:li:share:1").kind,
            CandidateKind::PostUrn
        );
    }
}
