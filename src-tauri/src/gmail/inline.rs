//! Inline images of a message (Phase 6, part B): the pictures an HTML mail shows with
//! `<img src="cid:...">`.
//!
//! When a body is downloaded, the sanitizer turns each such reference into a marker
//! (`sanitize::cid_references` lists them). This module gets the bytes of those images ready for
//! `db::save_body`: it keeps the bytes Gmail sent inline in the message, fetches the others
//! through `messages.attachments.get`, and drops everything the message does not show. Only
//! raster images up to 1 MB each and 20 per message are kept; SVG never is. They need no "Load
//! images" click: they are part of the message, not a request to anyone's server.

use super::{
    Error,
    api::Api,
    mime::{MAX_INLINE_IMAGE_BYTES, MAX_INLINE_IMAGES, is_raster_image},
};
use crate::db::NewAttachment;
use futures_util::{StreamExt, stream};
use log::warn;

/// Images fetched at the same time, through the same paced `Api`.
const PARALLEL: usize = 4;

/// Whether the message's HTML refers to this attachment's Content-ID.
fn is_referenced(attachment: &NewAttachment, referenced: &[String]) -> bool {
    attachment
        .content_id
        .as_deref()
        .is_some_and(|id| referenced.iter().any(|r| r == id))
}

/// Fills `data` of the attachments the HTML shows (`referenced`: Content-IDs from
/// `sanitize::cid_references`) and clears it for the others. Returns how many images are kept.
///
/// An image that Gmail left out of the message is fetched. A failure for one image only loses
/// that image (it shows its alt text). An error that would repeat for all of them (`offline`,
/// the sign-in) is returned instead, so the body is not stored half done and opening the message
/// again tries again.
pub async fn collect(
    api: &Api,
    message_remote_id: &str,
    attachments: &mut [NewAttachment],
    referenced: &[String],
) -> Result<usize, Error> {
    for attachment in attachments.iter_mut() {
        if !is_referenced(attachment, referenced) {
            attachment.data = None;
        }
    }
    let room =
        MAX_INLINE_IMAGES.saturating_sub(attachments.iter().filter(|a| a.data.is_some()).count());
    let to_fetch: Vec<(usize, String)> = attachments
        .iter()
        .enumerate()
        .filter(|(_, a)| a.data.is_none() && is_referenced(a, referenced))
        .filter(|(_, a)| is_raster_image(&a.mime_type))
        .filter(|(_, a)| (1..=MAX_INLINE_IMAGE_BYTES as i64).contains(&a.size))
        .filter_map(|(i, a)| a.remote_part_id.clone().map(|id| (i, id)))
        .take(room)
        .collect();

    let mut fetched = stream::iter(to_fetch)
        .map(|(i, id)| async move { (i, api.attachment_bytes(message_remote_id, &id).await) })
        .buffer_unordered(PARALLEL);
    while let Some((i, result)) = fetched.next().await {
        match result {
            Ok(bytes) if !bytes.is_empty() && bytes.len() <= MAX_INLINE_IMAGE_BYTES => {
                attachments[i].data = Some(bytes);
            }
            Ok(_) => warn!("an inline image is empty or over 1 MB and is not kept"),
            Err(e) if e.stops_a_run() => return Err(e),
            Err(e) => warn!("an inline image could not be fetched ({})", e.kind()),
        }
    }
    Ok(attachments.iter().filter(|a| a.data.is_some()).count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::test_support as mock;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

    fn image(cid: &str, data: Option<&[u8]>, size: i64) -> NewAttachment {
        NewAttachment {
            remote_part_id: Some(format!("ATT-{cid}")),
            part_id: Some("2".into()),
            filename: format!("{cid}.png"),
            mime_type: "image/png".into(),
            size,
            content_id: Some(cid.into()),
            is_inline: true,
            data: data.map(<[u8]>::to_vec),
        }
    }

    fn refs(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    async fn serving(bytes: &'static [u8]) -> mock::Server {
        mock::serve(move |_| {
            let body =
                serde_json::json!({"size": bytes.len(), "data": URL_SAFE_NO_PAD.encode(bytes)});
            (200, body.to_string())
        })
        .await
    }

    #[tokio::test]
    async fn bytes_of_images_the_message_does_not_show_are_dropped() {
        let server = serving(b"x").await;
        let mut files = vec![
            image("shown@x", Some(b"a"), 1),
            image("hidden@x", Some(b"b"), 1),
        ];

        let kept = collect(&mock::api(&server), "m1", &mut files, &refs(&["shown@x"]))
            .await
            .unwrap();

        assert_eq!(kept, 1);
        assert_eq!(files[0].data.as_deref(), Some(&b"a"[..]));
        assert_eq!(files[1].data, None);
        assert!(
            server.requests.lock().unwrap().is_empty(),
            "nothing needed fetching"
        );
    }

    #[tokio::test]
    async fn an_attachment_without_a_content_id_is_never_an_inline_image() {
        let server = serving(b"x").await;
        let mut file = image("a@x", Some(b"bytes"), 5);
        file.content_id = None;
        let mut files = vec![file];

        let kept = collect(&mock::api(&server), "m1", &mut files, &refs(&["a@x"]))
            .await
            .unwrap();

        assert_eq!(kept, 0);
        assert_eq!(files[0].data, None);
    }

    #[tokio::test]
    async fn the_limit_counts_images_sent_inline_and_images_fetched_together() {
        let server = serving(b"fetched").await;
        let mut files: Vec<NewAttachment> = (0..15)
            .map(|i| image(&format!("i{i}@x"), Some(b"inline"), 6))
            .collect();
        files.extend((0..15).map(|i| image(&format!("f{i}@x"), None, 500)));
        let all: Vec<String> = files.iter().filter_map(|f| f.content_id.clone()).collect();

        let kept = collect(&mock::api(&server), "m1", &mut files, &all)
            .await
            .unwrap();

        assert_eq!(kept, MAX_INLINE_IMAGES);
        assert_eq!(
            server.requests.lock().unwrap().len(),
            5,
            "only the room that was left"
        );
    }

    #[tokio::test]
    async fn an_image_whose_fetched_bytes_are_too_big_or_empty_is_not_kept() {
        static BIG: [u8; MAX_INLINE_IMAGE_BYTES + 1] = [1; MAX_INLINE_IMAGE_BYTES + 1];
        let big = serving(&BIG).await;
        let mut files = vec![image("a@x", None, 500)]; // announced small, really big
        assert_eq!(
            collect(&mock::api(&big), "m1", &mut files, &refs(&["a@x"]))
                .await
                .unwrap(),
            0
        );
        assert_eq!(files[0].data, None);

        let empty = serving(b"").await;
        let mut files = vec![image("a@x", None, 500)];
        assert_eq!(
            collect(&mock::api(&empty), "m1", &mut files, &refs(&["a@x"]))
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn offline_is_returned_and_one_refused_image_is_not() {
        let dead = serving(b"x").await;
        let port = {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let offline = mock::api(&dead).for_test(format!("http://127.0.0.1:{port}"));
        let mut files = vec![image("a@x", None, 500), image("b@x", None, 500)];
        let result = collect(&offline, "m1", &mut files, &refs(&["a@x", "b@x"])).await;
        assert!(matches!(result, Err(Error::Offline)));

        let refused = mock::serve(|_| (404, "{}".into())).await;
        let mut files = vec![image("a@x", None, 500)];
        let kept = collect(&mock::api(&refused), "m1", &mut files, &refs(&["a@x"]))
            .await
            .unwrap();
        assert_eq!(kept, 0, "a 404 only loses the image");
    }
}
