//! What the caller is asking X to publish.
//!
//! A request carries its own identity: the account, the text verbatim, optional
//! media, and the asset key that makes cross-account duplicate detection
//! possible. Nothing is inferred from a filesystem path and nothing is edited —
//! the text that is priced is the text that is sent.
//!
//! # Multi-image support (`H-10`, `M-07`)
//!
//! `media` is a `Vec`, because X accepts up to four images in one tweet. The
//! valid combinations are enforced by [`PublishRequest::media_violation`]:
//!
//! * zero items — a text-only post;
//! * one to four `tweet_image`s;
//! * exactly one `tweet_gif`;
//! * exactly one `tweet_video`.
//!
//! A video or GIF mixed with images, or two videos, is refused locally rather
//! than by X after the upload.
//!
//! # Weighted length (`H-10`)
//!
//! [`PublishRequest::text_length`] is X's weighted count, not `chars().count()`:
//! URLs weigh 23 whatever their length, and CJK/emoji weigh 2. See
//! [`crate::text`].

use crate::cost::Cost;
use crate::error::XError;
use crate::media::{Media, MediaCategory, MAX_IMAGES_PER_TWEET};
use crate::text;

/// One planned post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishRequest {
    /// X user id of the publishing account. An id, not a handle: handles change.
    pub account: String,
    /// The text exactly as the user wrote it.
    pub text: String,
    /// Media items, when the post is not text-only.
    ///
    /// Empty for a text post; one to four images, or one GIF, or one video.
    pub media: Vec<Media>,
    /// Content identity used by the cross-account duplicate rule. Required for
    /// media posts; ignored for text-only posts.
    pub asset_key: Option<String>,
}

impl PublishRequest {
    /// A text-only post.
    #[must_use]
    pub fn text(account: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            account: account.into(),
            text: text.into(),
            media: Vec::new(),
            asset_key: None,
        }
    }

    /// Add one media item.
    #[must_use]
    pub fn with_media(mut self, media: Media) -> Self {
        self.media.push(media);
        self
    }

    /// Add several media items (multi-image).
    #[must_use]
    pub fn with_media_items(mut self, media: Vec<Media>) -> Self {
        self.media = media;
        self
    }

    #[must_use]
    pub fn with_asset_key(mut self, asset_key: impl Into<String>) -> Self {
        self.asset_key = Some(asset_key.into());
        self
    }

    /// The measured length, counted the way X counts it.
    ///
    /// Weighted units over the NFC form: a URL is 23, CJK and emoji are 2.
    #[must_use]
    pub fn text_length(&self) -> usize {
        text::weighted_length(&self.text)
    }

    /// Whether the text contains a URL, and therefore costs the URL price.
    #[must_use]
    pub fn has_url(&self) -> bool {
        Cost::for_text(&self.text).has_url
    }

    /// This post's price, before anything is sent.
    #[must_use]
    pub fn cost(&self) -> Cost {
        Cost::for_text(&self.text)
    }

    /// Whether the post has no publishable content at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.media.is_empty()
    }

    /// The media categories, in order, or the first one X cannot take.
    pub fn categories(&self) -> Result<Vec<MediaCategory>, XError> {
        self.media
            .iter()
            .map(|media| {
                media
                    .category()
                    .ok_or_else(|| XError::UnsupportedMediaType {
                        media_type: media.media_type.clone(),
                    })
            })
            .collect()
    }

    /// Whether the media combination is one X accepts.
    ///
    /// Checked before any upload, so a five-image post is refused in
    /// microseconds instead of after 25 MiB of `append` calls.
    pub fn media_violation(&self) -> Option<XError> {
        let categories = match self.categories() {
            Ok(categories) => categories,
            Err(error) => return Some(error),
        };
        if categories.is_empty() {
            return None;
        }
        let videos = categories
            .iter()
            .filter(|category| **category == MediaCategory::TweetVideo)
            .count();
        let gifs = categories
            .iter()
            .filter(|category| **category == MediaCategory::TweetGif)
            .count();
        let images = categories
            .iter()
            .filter(|category| **category == MediaCategory::TweetImage)
            .count();

        if videos > 1 || gifs > 1 {
            return Some(XError::MixedMediaNotSupported);
        }
        if (videos == 1 || gifs == 1) && images > 0 {
            return Some(XError::MixedMediaNotSupported);
        }
        if images > MAX_IMAGES_PER_TWEET {
            return Some(XError::TooManyMedia {
                count: images,
                limit: MAX_IMAGES_PER_TWEET,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::MediaSource;

    fn image() -> Media {
        Media::new(MediaSource::Bytes(vec![0u8; 4]), "image/jpeg")
    }

    fn gif() -> Media {
        Media::new(MediaSource::Bytes(vec![0u8; 4]), "image/gif")
    }

    fn video() -> Media {
        Media::new(MediaSource::Bytes(vec![0u8; 4]), "video/mp4")
    }

    #[test]
    fn a_text_post_has_no_media_and_no_violation() {
        let request = PublishRequest::text("acct", "hello");
        assert!(request.media.is_empty());
        assert!(request.media_violation().is_none());
        assert!(!request.is_empty());
    }

    #[test]
    fn four_images_are_accepted_and_five_are_refused() {
        let four = PublishRequest::text("acct", "x").with_media_items(vec![image(); 4]);
        assert!(four.media_violation().is_none());
        let five = PublishRequest::text("acct", "x").with_media_items(vec![image(); 5]);
        assert!(matches!(
            five.media_violation(),
            Some(XError::TooManyMedia { count: 5, limit: 4 })
        ));
    }

    #[test]
    fn a_video_mixed_with_an_image_is_refused() {
        let mixed = PublishRequest::text("acct", "x").with_media_items(vec![video(), image()]);
        assert!(matches!(
            mixed.media_violation(),
            Some(XError::MixedMediaNotSupported)
        ));
    }

    #[test]
    fn two_videos_or_two_gifs_are_refused() {
        let two_videos = PublishRequest::text("acct", "x").with_media_items(vec![video(), video()]);
        assert!(matches!(
            two_videos.media_violation(),
            Some(XError::MixedMediaNotSupported)
        ));
        let two_gifs = PublishRequest::text("acct", "x").with_media_items(vec![gif(), gif()]);
        assert!(matches!(
            two_gifs.media_violation(),
            Some(XError::MixedMediaNotSupported)
        ));
    }

    #[test]
    fn an_unsupported_mime_type_is_refused_before_any_upload() {
        let pdf = Media::new(MediaSource::Bytes(vec![0u8; 4]), "application/pdf");
        let request = PublishRequest::text("acct", "x").with_media(pdf);
        assert!(matches!(
            request.media_violation(),
            Some(XError::UnsupportedMediaType { .. })
        ));
    }

    #[test]
    fn the_text_length_is_the_weighted_one() {
        let request = PublishRequest::text("acct", "https://example.com/a/very/long/path");
        assert_eq!(request.text_length(), text::URL_WEIGHT);
        let cjk = PublishRequest::text("acct", "日本語");
        assert_eq!(cjk.text_length(), 6);
    }

    #[test]
    fn a_media_only_post_is_not_empty() {
        let request = PublishRequest::text("acct", "").with_media(image());
        assert!(!request.is_empty());
    }
}
