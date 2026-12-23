//! The Instagram feed-image transport rule must fire in the PREVIEW, not only
//! at publish time.
//!
//! Meta fetches feed images from a public URL and cannot take an image file, so
//! the Instagram adapter refuses a local image with
//! `instagram.image.needs_public_url`. The route planner and the preflight
//! blocker must say the same thing before the tap: a local Instagram image is a
//! blocker, a local Instagram video is not.

use std::path::PathBuf;

use xpst_core::content::{ContentType, MediaKind, MediaTransportRule};
use xpst_core::ingest::DestinationCapability;
use xpst_core::plan::{plan, DestinationState, MediaMeasurement, RouteRequest};
use xpst_core::preflight::{
    build_route_plan, media_transport_blocker, plan_post, AuthReadiness, MediaVerdict, PlanRequest,
    PreflightHost, PreflightIssue, QuotaReadiness, TransformPlan,
};

struct Host;

impl PreflightHost for Host {
    fn enabled(&self, _: &str) -> bool {
        true
    }
    fn auth(&self, _: &str) -> AuthReadiness {
        AuthReadiness::unchecked()
    }
    fn quota(&self, _: &str) -> QuotaReadiness {
        QuotaReadiness::unchecked()
    }
    fn verify_media(&self, _: &str, _: &str, _: bool) -> MediaVerdict {
        MediaVerdict::default()
    }
    fn transform(&self, platform: &str, _: &str) -> TransformPlan {
        TransformPlan::transcode(platform, "test host")
    }
    fn risk_advisory(&self, _: &str) -> Option<PreflightIssue> {
        None
    }
    fn tiktok_route(&self) -> Option<xpst_core::visibility::TiktokRoute> {
        None
    }
}

fn temp_media(name: &str, bytes: &[u8]) -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("xpst-ig-transport-{}-{name}", std::process::id()));
    std::fs::write(&path, bytes).expect("write temp media");
    path
}

fn measurement(container: &str) -> MediaMeasurement {
    MediaMeasurement {
        container: container.to_owned(),
        size_bytes: Some(1024),
        name: Some(format!("clip{container}")),
        duration_s: None,
        width: None,
        height: None,
        video_codec: None,
        has_audio: false,
    }
}

#[test]
fn the_per_modality_table_refuses_an_instagram_image_and_accepts_a_video() {
    assert_eq!(
        xpst_core::content::media_transport_for("instagram", None, Some(MediaKind::Image)),
        MediaTransportRule::PublicUrlOnly
    );
    assert_eq!(
        xpst_core::content::media_transport_for("instagram", None, Some(MediaKind::Video)),
        MediaTransportRule::LocalFileOrPublicUrl
    );
}

#[test]
fn the_blocker_names_the_adapters_code_and_requirement_for_an_instagram_image() {
    let (code, message) =
        media_transport_blocker("instagram", "/tmp/photo.jpg").expect("a local image is refused");
    assert_eq!(code, "instagram.image.needs_public_url");
    assert_eq!(
        message,
        xpst_core::content::INSTAGRAM_IMAGE_PUBLIC_URL_REQUIREMENT
    );
    assert!(
        media_transport_blocker("instagram", "/tmp/clip.mp4").is_none(),
        "a local Instagram video is uploadable"
    );
    assert!(
        media_transport_blocker("instagram", "https://cdn.example.com/photo.jpg").is_none(),
        "a public image URL is what Instagram takes"
    );
}

#[test]
fn a_local_instagram_image_is_a_preflight_blocker_while_a_video_is_not() {
    let image = temp_media("photo.jpg", b"\xff\xd8\xff\xd9");
    let video = temp_media("clip.mp4", b"\x00\x00\x00\x18ftypmp42");

    let image_plan = plan_post(
        &Host,
        &PlanRequest {
            media_paths: vec![image.to_string_lossy().into_owned()],
            caption: "caption".to_owned(),
            include_readiness: false,
            include_transform: false,
            ..PlanRequest::default()
        },
        &["instagram".to_owned()],
    );
    let instagram = image_plan.platform("instagram").expect("instagram plan");
    let codes: Vec<&str> = instagram
        .hard_blockers
        .iter()
        .map(|issue| issue.code.as_str())
        .collect();
    assert!(
        codes.contains(&"instagram.image.needs_public_url"),
        "a local Instagram image must be blocked in the preview: {codes:?}"
    );
    assert!(!image_plan.ready());

    let video_plan = plan_post(
        &Host,
        &PlanRequest {
            media_paths: vec![video.to_string_lossy().into_owned()],
            caption: "caption".to_owned(),
            include_readiness: false,
            include_transform: false,
            ..PlanRequest::default()
        },
        &["instagram".to_owned()],
    );
    let instagram = video_plan.platform("instagram").expect("instagram plan");
    let codes: Vec<&str> = instagram
        .hard_blockers
        .iter()
        .map(|issue| issue.code.as_str())
        .collect();
    assert!(
        !codes.contains(&"instagram.image.needs_public_url"),
        "a local Instagram video is uploadable: {codes:?}"
    );

    std::fs::remove_file(image).ok();
    std::fs::remove_file(video).ok();
}

#[test]
fn the_route_plan_refuses_a_local_instagram_image_and_accepts_a_video() {
    let image = temp_media("route-photo.jpg", b"\xff\xd8\xff\xd9");
    let video = temp_media("route-clip.mp4", b"\x00\x00\x00\x18ftypmp42");

    let image_route = build_route_plan(
        &Host,
        &PlanRequest {
            media_paths: vec![image.to_string_lossy().into_owned()],
            caption: "caption".to_owned(),
            requested: Some(vec!["instagram".to_owned()]),
            include_readiness: false,
            include_transform: false,
            probe_media: true,
            ..PlanRequest::default()
        },
    );
    let destination = image_route
        .destinations
        .iter()
        .find(|item| item.platform == "instagram")
        .expect("instagram destination");
    assert_eq!(destination.state, "unsupported_format");
    assert!(!destination.will_post());
    assert!(
        destination
            .blockers
            .iter()
            .any(|issue| issue.code == "instagram.image.needs_public_url"),
        "blockers: {:?}",
        destination.blockers
    );
    assert!(image_route.posting_destinations().is_empty());

    let video_route = build_route_plan(
        &Host,
        &PlanRequest {
            media_paths: vec![video.to_string_lossy().into_owned()],
            caption: "caption".to_owned(),
            requested: Some(vec!["instagram".to_owned()]),
            include_readiness: false,
            include_transform: false,
            probe_media: true,
            ..PlanRequest::default()
        },
    );
    let destination = video_route
        .destinations
        .iter()
        .find(|item| item.platform == "instagram")
        .expect("instagram destination");
    assert_eq!(destination.state, "posted");
    assert!(destination.will_post());

    std::fs::remove_file(image).ok();
    std::fs::remove_file(video).ok();
}

#[test]
fn the_route_planner_refuses_a_local_instagram_image_and_accepts_a_video() {
    let capability =
        DestinationCapability::built_in("instagram", true, true).expect("instagram capability");

    let image = plan(
        &RouteRequest::new(vec![measurement(".jpg")], "caption"),
        std::slice::from_ref(&capability),
    );
    let verdict = image.destination("instagram").expect("instagram verdict");
    assert!(!verdict.accepted);
    assert_eq!(verdict.state, DestinationState::UnsupportedFormat);
    assert_eq!(
        verdict.refusals.first().map(|reason| reason.code.as_str()),
        Some("instagram.image.needs_public_url")
    );
    assert_eq!(
        verdict
            .refusals
            .first()
            .map(|reason| reason.message.as_str()),
        Some(xpst_core::content::INSTAGRAM_IMAGE_PUBLIC_URL_REQUIREMENT)
    );

    let video = plan(
        &RouteRequest::new(vec![measurement(".mp4")], "caption"),
        std::slice::from_ref(&capability),
    );
    let verdict = video.destination("instagram").expect("instagram verdict");
    assert!(verdict.accepted, "refusals: {:?}", verdict.refusals);
    assert_eq!(verdict.state, DestinationState::Posted);
    assert_eq!(verdict.content_type.as_deref(), Some("video"));
    assert_eq!(
        verdict.content_type.as_deref(),
        Some(ContentType::Video.as_str())
    );
}
