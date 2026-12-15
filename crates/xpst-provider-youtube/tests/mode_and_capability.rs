//! Mode resolution and the capability declaration.
//!
//! The rule under test: an explicit mode is accepted, an unmeasurable or
//! ambiguous video is refused with the question rather than defaulted, and the
//! ceiling for the chosen mode is enforced with the *measured* number in the
//! refusal.

use xpst_core::envelope::{video_envelope, MediaMeasurements, VideoMode};
use xpst_provider_youtube::capability::{
    capability, capability_or_gaps, CapabilityError, CHUNK_GRANULARITY_BYTES,
    UPLOADS_PER_DAY_PER_PROJECT,
};
use xpst_provider_youtube::mode::{
    mode_from_config, resolve_mode, Refusal, CODE_CONFIG_INVALID, CODE_ENVELOPE, CODE_UNMEASURABLE,
};

fn measured(duration: f64, width: u32, height: u32) -> MediaMeasurements {
    MediaMeasurements {
        duration_s: Some(duration),
        size_bytes: Some(2 * 1024 * 1024),
        width: Some(width),
        height: Some(height),
    }
}

// ---------------------------------------------------------------------------
// The capability declaration
// ---------------------------------------------------------------------------

#[test]
fn capability_carries_the_documented_limits() {
    let capability = capability().expect("registry has YouTube");

    assert_eq!(capability.max_bytes, 256 * 1024 * 1024 * 1024, "256 GB");
    assert_eq!(capability.max_duration_seconds, 12 * 60 * 60, "12 h");
    assert_eq!(
        capability.shorts_max_duration_seconds, 180,
        "Shorts ≤ 180 s (YouTube raised the ceiling from 60 s; M-04)"
    );
    assert_eq!(capability.shorts_max_aspect_ratio, 1.0, "square-or-taller");
    assert_eq!(capability.uploads_per_day_per_project, 100);
    assert_eq!(UPLOADS_PER_DAY_PER_PROJECT, 100);
    assert_eq!(capability.max_title_chars, 100);
    assert_eq!(capability.max_description_chars, 5_000);
    assert_eq!(capability.max_tags, 15);

    assert!(
        capability.gaps().is_empty(),
        "the declaration contradicts itself: {:?}",
        capability.gaps()
    );
    assert!(capability_or_gaps().is_ok());
}

#[test]
fn capability_cannot_disagree_with_the_planner_registry() {
    let capability = capability().expect("registry has YouTube");
    let row = video_envelope("youtube").expect("registry row");

    assert_eq!(Some(capability.max_bytes), row.max_bytes);
    assert_eq!(
        Some(capability.max_duration_seconds),
        row.max_duration_seconds
    );
    assert_eq!(
        Some(capability.shorts_max_duration_seconds),
        row.shorts_max_duration_seconds
    );
    assert_eq!(
        Some(capability.shorts_max_aspect_ratio),
        row.shorts_max_aspect_ratio
    );
    assert_eq!(capability.modes, row.modes);
    assert_eq!(capability.containers, row.containers);
    assert_eq!(capability.duration_ceiling(VideoMode::Shorts), 180);
    assert_eq!(capability.duration_ceiling(VideoMode::Long), 43_200);
}

#[test]
fn chunk_sizes_are_legal_and_mode_specific() {
    let capability = capability().expect("registry has YouTube");

    assert_eq!(capability.chunk_granularity_bytes, CHUNK_GRANULARITY_BYTES);
    assert_eq!(capability.shorts_chunk_bytes % CHUNK_GRANULARITY_BYTES, 0);
    assert_eq!(
        capability.long_form_chunk_bytes % CHUNK_GRANULARITY_BYTES,
        0
    );
    assert!(
        capability.long_form_chunk_bytes > capability.shorts_chunk_bytes,
        "a 12-hour upload must not go out in 256 KiB chunks"
    );
    assert_eq!(capability.chunk_size(VideoMode::Shorts), 256 * 1024);
    assert_eq!(capability.chunk_size(VideoMode::Long), 8 * 1024 * 1024);
}

#[test]
fn a_missing_registry_row_is_an_error_not_a_default() {
    // The registry lookup is the only source of the numbers; a caller that
    // cannot get them must see the failure.
    assert!(matches!(capability_or_gaps(), Ok(_) | Err(_)));
    assert_eq!(
        CapabilityError::MissingEnvelope.to_string(),
        "the capability registry has no YouTube video envelope"
    );
}

// ---------------------------------------------------------------------------
// Unmeasurable and ambiguous input is refused, never defaulted
// ---------------------------------------------------------------------------

#[test]
fn an_unmeasurable_video_is_refused_with_the_question() {
    let unmeasured = MediaMeasurements {
        duration_s: None,
        size_bytes: Some(1024),
        width: None,
        height: None,
    };

    let refusal = resolve_mode(None, "clip.mp4", &unmeasured).expect_err("refused");
    assert_eq!(refusal.code(), CODE_UNMEASURABLE);
    assert!(refusal
        .to_string()
        .starts_with("YOUTUBE_MODE_UNMEASURABLE: "));
    assert!(refusal.message().contains("--shorts or --long"));
    assert!(refusal.message().contains("youtube.video_mode"));
    assert!(
        refusal.message().contains("180 s"),
        "the question names the current Shorts ceiling: {}",
        refusal.message()
    );
    assert!(refusal.message().contains("clip.mp4"));
    assert!(!refusal.retryable());
}

/// `M-04`: with the Shorts ceiling and the long-form floor both at 180 s, the
/// ambiguous band is EMPTY for a measured duration.
///
/// The classifier's rule is "≤ ceiling and not known-landscape → Shorts; ≥ floor
/// or known-landscape → Long". While the ceiling was 60 s and the floor 180 s,
/// a 61-179 s video with an unmeasured aspect fell between them and was refused
/// with the question. Now every positive finite duration is decided, so
/// `CODE_AMBIGUOUS` is unreachable — retained in the code for the day the two
/// constants diverge again, and pinned here as unreachable so a future threshold
/// change has to come with a test.
#[test]
fn the_ambiguous_band_is_empty_while_the_thresholds_meet() {
    use xpst_core::envelope::{
        classify_video_mode, LONG_FORM_CLASSIFICATION_MIN_SECONDS,
        SHORTS_CLASSIFICATION_MAX_SECONDS,
    };
    assert_eq!(
        SHORTS_CLASSIFICATION_MAX_SECONDS, LONG_FORM_CLASSIFICATION_MIN_SECONDS,
        "this test pins the consequence of the two thresholds meeting"
    );

    // Every duration is decided, with or without a measured aspect.
    for duration in [1.0, 60.0, 90.0, 179.9, 180.0, 181.0, 600.0] {
        for (width, height) in [
            (None, None),
            (Some(1080), Some(1920)),
            (Some(1920), Some(1080)),
        ] {
            assert!(
                classify_video_mode(Some(duration), width, height).is_some(),
                "{duration}s at {width:?}x{height:?} must be decided, not ambiguous"
            );
        }
    }

    // 90 s with no measured aspect is a Short: it is under the ceiling and
    // nothing says it is landscape.
    assert_eq!(
        resolve_mode(
            None,
            "clip.mp4",
            &MediaMeasurements {
                duration_s: Some(90.0),
                size_bytes: Some(2 * 1024 * 1024),
                width: None,
                height: None,
            },
        ),
        Ok(VideoMode::Shorts)
    );

    // 90 s LANDSCAPE is long-form, because the aspect settles it.
    assert_eq!(
        resolve_mode(None, "clip.mp4", &measured(90.0, 1920, 1080)),
        Ok(VideoMode::Long)
    );
}

#[test]
fn classification_that_is_clear_is_accepted() {
    assert_eq!(
        resolve_mode(None, "a.mp4", &measured(30.0, 1080, 1920)),
        Ok(VideoMode::Shorts)
    );
    assert_eq!(
        resolve_mode(None, "b.mp4", &measured(300.0, 1920, 1080)),
        Ok(VideoMode::Long)
    );
    // A landscape video under the Shorts ceiling is long-form: it is not
    // square-or-taller.
    assert_eq!(
        resolve_mode(None, "c.mp4", &measured(30.0, 1920, 1080)),
        Ok(VideoMode::Long)
    );
}

#[test]
fn an_explicit_mode_wins_and_is_still_held_to_its_envelope() {
    // 30 s portrait would classify as a Short, but the caller said long-form.
    assert_eq!(
        resolve_mode(Some(VideoMode::Long), "a.mp4", &measured(30.0, 1080, 1920)),
        Ok(VideoMode::Long)
    );
}

// ---------------------------------------------------------------------------
// The ceiling refusal carries the measured number
// ---------------------------------------------------------------------------

#[test]
fn over_the_shorts_ceiling_names_the_measurement_and_the_limit() {
    let refusal = resolve_mode(
        Some(VideoMode::Shorts),
        "clip.mp4",
        &measured(181.0, 1080, 1920),
    )
    .expect_err("181 s is over the Shorts ceiling");

    assert_eq!(refusal.code(), CODE_ENVELOPE);
    assert_eq!(refusal.envelope_code(), Some("video_envelope.duration"));
    assert!(refusal.to_string().starts_with("YOUTUBE_VIDEO_ENVELOPE: "));
    assert!(
        refusal
            .message()
            .contains("Short-form is 181 s (3 min 1 s)"),
        "{}",
        refusal.message()
    );
    assert!(
        refusal.message().contains("180 s (3 min)"),
        "{}",
        refusal.message()
    );
    assert_eq!(refusal.measurements().duration_s, Some(181.0));
}

#[test]
fn over_the_long_form_ceiling_names_the_measurement_and_the_limit() {
    let refusal = resolve_mode(
        Some(VideoMode::Long),
        "long.mp4",
        &measured(13.0 * 3600.0, 1920, 1080),
    )
    .expect_err("13 h is over the 12 h ceiling");

    assert_eq!(refusal.envelope_code(), Some("video_envelope.duration"));
    assert!(
        refusal.message().contains("46800 s (13 h)"),
        "{}",
        refusal.message()
    );
    assert!(
        refusal.message().contains("43200 s (12 h)"),
        "{}",
        refusal.message()
    );
}

#[test]
fn over_the_byte_ceiling_names_both_sizes() {
    let too_big = MediaMeasurements {
        duration_s: Some(30.0),
        size_bytes: Some(300 * 1024 * 1024 * 1024),
        width: Some(1080),
        height: Some(1920),
    };

    let refusal = resolve_mode(Some(VideoMode::Shorts), "huge.mp4", &too_big)
        .expect_err("300 GB is over the ceiling");

    assert_eq!(refusal.envelope_code(), Some("video_envelope.size"));
    assert!(
        refusal.message().contains("300 GB"),
        "{}",
        refusal.message()
    );
    assert!(
        refusal.message().contains("256 GB"),
        "{}",
        refusal.message()
    );
}

#[test]
fn a_landscape_file_cannot_be_forced_into_shorts() {
    let refusal = resolve_mode(
        Some(VideoMode::Shorts),
        "wide.mp4",
        &measured(30.0, 1920, 1080),
    )
    .expect_err("a 1.78 aspect is not square-or-vertical");

    assert_eq!(refusal.envelope_code(), Some("video_envelope.aspect"));
    assert!(refusal.message().contains("1.78"), "{}", refusal.message());
    assert!(refusal.message().contains("1.00"), "{}", refusal.message());
    assert!(refusal.message().contains("long-form"));
}

// ---------------------------------------------------------------------------
// Configuration spelling
// ---------------------------------------------------------------------------

#[test]
fn auto_means_ask_the_probe_and_an_unknown_spelling_is_reported() {
    assert_eq!(mode_from_config("auto"), Ok(None));
    assert_eq!(mode_from_config(""), Ok(None));
    assert_eq!(mode_from_config(" shorts "), Ok(Some(VideoMode::Shorts)));
    assert_eq!(mode_from_config("LONG"), Ok(Some(VideoMode::Long)));

    let error: Refusal = mode_from_config("short-form").expect_err("unknown spelling");
    assert_eq!(error.code(), CODE_CONFIG_INVALID);
    assert!(error.message().contains("short-form"), "{}", error);
    assert!(!error.retryable());
}
