//! PDF documents a tool asks the model to read.
//!
//! A tool (`file_read`) declares a local PDF as a [`MarkerKind::Pdf`]
//! attachment on its result. Just before dispatch, [`attach_pdf_documents`]
//! turns each one in the current user turn into a `data:application/pdf`
//! URI when the model reads PDFs, and otherwise drops it with a note in the
//! result, so the model is never told about a document it does not get.
//! Adapters that read PDFs ([`pdf_data_uri_payload`]) send the URI as a
//! document part; the others never see one.
//!
//! The history keeps the path, never the bytes. Earlier turns' tool results
//! lose their attachments during multimodal preparation, so a PDF is sent
//! for the turn that read it and not on every later request.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use zeroclaw_api::media::{MarkerKind, RenderedMarker};
use zeroclaw_api::model_provider::ChatMessage;
use zeroclaw_api::tool_carrier::{CarrierKind, classify, rebuild_carrier};

/// The largest PDF sent to a model, in bytes: `file_read`'s own limit.
pub const MAX_PDF_BYTES: u64 = 10 * 1024 * 1024;

/// The most PDF bytes one request carries. Base64 makes them a third larger;
/// this keeps a request far below Anthropic's size limit and its context.
pub const MAX_PDF_REQUEST_BYTES: u64 = 20 * 1024 * 1024;

const PDF_DATA_URI_PREFIX: &str = "data:application/pdf;base64,";

/// Whether `bytes` are a PDF: the `%PDF-` header within the first kilobyte,
/// where the PDF specification lets readers look for it.
pub fn looks_like_pdf(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(1024)]
        .windows(5)
        .any(|window| window == b"%PDF-")
}

/// The base64 payload of a PDF data URI this module wrote, or `None` for any
/// other target (a path, an image, a malformed URI).
pub fn pdf_data_uri_payload(target: &str) -> Option<&str> {
    let payload = target.strip_prefix(PDF_DATA_URI_PREFIX)?;
    let canonical = !payload.is_empty()
        && payload.len() % 4 == 0
        && payload
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
    canonical.then_some(payload)
}

/// Turn the PDF attachments of the current user turn's tool results into
/// data URIs when `model_reads_pdf`, newest first within
/// [`MAX_PDF_REQUEST_BYTES`]. A PDF that is not sent is dropped from the
/// attachments and the result says why.
///
/// Only native (`role = "tool"`) results carry a PDF: a prompt-mode result
/// is user text, where a data URI would be billed as prose.
pub async fn attach_pdf_documents(
    messages: Vec<ChatMessage>,
    model_reads_pdf: bool,
) -> Vec<ChatMessage> {
    let current_turn = crate::multimodal::current_turn_tool_result_indices(&messages);
    let mut budget = MAX_PDF_REQUEST_BYTES;
    let mut messages = messages;
    for index in (0..messages.len()).rev() {
        if !current_turn.contains(&index) {
            continue;
        }
        let message = &messages[index];
        let Some(mut parts) = classify(&message.role, &message.content) else {
            continue;
        };
        if !parts.declared
            || !parts
                .attachments
                .iter()
                .any(|marker| marker.kind == MarkerKind::Pdf)
        {
            continue;
        }

        let can_send = model_reads_pdf && parts.kind == CarrierKind::Native;
        let mut notes = Vec::new();
        let mut attachments = Vec::with_capacity(parts.attachments.len());
        for marker in parts.attachments.iter().rev() {
            if marker.kind != MarkerKind::Pdf {
                attachments.push(marker.clone());
                continue;
            }
            if !can_send {
                notes.push(format!(
                    "{} was not shown: this model cannot read PDF documents",
                    marker.target
                ));
                continue;
            }
            match load_pdf(&marker.target, budget).await {
                Ok(bytes) => {
                    budget -= bytes.len() as u64;
                    attachments.push(RenderedMarker {
                        target: format!("{PDF_DATA_URI_PREFIX}{}", STANDARD.encode(&bytes)),
                        kind: MarkerKind::Pdf,
                    });
                }
                Err(reason) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "message_index": index,
                                "reason": reason,
                            })),
                        "pdf_input: PDF attachment not sent"
                    );
                    notes.push(format!("{} was not shown: {reason}", marker.target));
                }
            }
        }
        attachments.reverse();
        notes.reverse();
        for note in notes {
            let body = parts.text.trim_end();
            parts.text = if body.is_empty() {
                format!("[{note}]")
            } else {
                format!("{body}\n\n[{note}]")
            };
        }
        let content = rebuild_carrier(&message.role, &message.content, &parts, &attachments);
        messages[index].content = content;
    }
    messages
}

/// Read a declared PDF for sending: within the per-file limit and what is
/// left of this request's, and still a PDF (the file may have changed since
/// the tool read it).
async fn load_pdf(path: &str, budget: u64) -> Result<Vec<u8>, String> {
    let size = tokio::fs::metadata(path)
        .await
        .map_err(|error| format!("it could not be read ({error})"))?
        .len();
    if size > MAX_PDF_BYTES {
        return Err(format!(
            "it is {size} bytes, over the {MAX_PDF_BYTES}-byte limit"
        ));
    }
    if size > budget {
        return Err("this request already carries as many PDF bytes as it can".to_string());
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| format!("it could not be read ({error})"))?;
    if bytes.len() as u64 > MAX_PDF_BYTES.min(budget) {
        return Err("it grew past the size limit while being read".to_string());
    }
    if !looks_like_pdf(&bytes) {
        return Err("it is no longer a PDF".to_string());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_api::tool_carrier::{
        parse_native_tool_carrier, render_native_attachments, render_prompt_tool_carrier,
    };

    const PDF: &[u8] = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";

    fn pdf_marker(target: &str) -> RenderedMarker {
        RenderedMarker {
            target: target.to_string(),
            kind: MarkerKind::Pdf,
        }
    }

    fn tool_result(body: &str, attachments: &[RenderedMarker]) -> ChatMessage {
        ChatMessage::tool(
            serde_json::json!({
                "tool_call_id": "call-1",
                "content": body,
                "attachments": render_native_attachments(attachments),
            })
            .to_string(),
        )
    }

    fn write_pdf(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        path.display().to_string()
    }

    #[test]
    fn looks_like_pdf_finds_the_header_in_the_first_kilobyte() {
        assert!(looks_like_pdf(PDF));
        let mut late = vec![b' '; 1000];
        late.extend_from_slice(PDF);
        assert!(looks_like_pdf(&late));
        let mut too_late = vec![b' '; 1024];
        too_late.extend_from_slice(PDF);
        assert!(!looks_like_pdf(&too_late));
        assert!(!looks_like_pdf(b"\x89PNG\r\n\x1a\n"));
        assert!(!looks_like_pdf(b""));
    }

    #[test]
    fn pdf_data_uri_payload_accepts_only_canonical_pdf_uris() {
        assert_eq!(
            pdf_data_uri_payload("data:application/pdf;base64,JVBERi0x"),
            Some("JVBERi0x")
        );
        assert_eq!(pdf_data_uri_payload("/tmp/a.pdf"), None);
        assert_eq!(pdf_data_uri_payload("data:image/png;base64,AAAA"), None);
        assert_eq!(pdf_data_uri_payload("data:application/pdf;base64,"), None);
        assert_eq!(
            pdf_data_uri_payload("data:application/pdf;base64,abc"),
            None
        );
        assert_eq!(
            pdf_data_uri_payload("data:application/pdf;base64,ab\"}c"),
            None
        );
    }

    #[tokio::test]
    async fn a_current_turn_pdf_becomes_a_data_uri() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pdf(&dir, "ticket.pdf", PDF);
        let history = vec![
            ChatMessage::user("what time is the train?"),
            tool_result("File: ticket.pdf", &[pdf_marker(&path)]),
        ];

        let prepared = attach_pdf_documents(history, true).await;

        let parts = parse_native_tool_carrier(&prepared[1].content).unwrap();
        assert_eq!(parts.text, "File: ticket.pdf");
        assert_eq!(parts.attachments.len(), 1);
        assert_eq!(parts.attachments[0].kind, MarkerKind::Pdf);
        let payload = pdf_data_uri_payload(&parts.attachments[0].target).unwrap();
        assert_eq!(STANDARD.decode(payload).unwrap(), PDF);
    }

    #[tokio::test]
    async fn a_model_that_cannot_read_pdfs_is_told_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pdf(&dir, "ticket.pdf", PDF);
        let history = vec![
            ChatMessage::user("what time is the train?"),
            tool_result("File: ticket.pdf", &[pdf_marker(&path)]),
        ];

        let prepared = attach_pdf_documents(history, false).await;

        let parts = parse_native_tool_carrier(&prepared[1].content).unwrap();
        assert!(parts.attachments.is_empty());
        assert_eq!(
            parts.text,
            format!(
                "File: ticket.pdf\n\n[{path} was not shown: this model cannot read PDF documents]"
            )
        );
    }

    #[tokio::test]
    async fn earlier_turns_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pdf(&dir, "ticket.pdf", PDF);
        let earlier = tool_result("File: ticket.pdf", &[pdf_marker(&path)]);
        let history = vec![
            ChatMessage::user("what time is the train?"),
            earlier.clone(),
            ChatMessage::assistant("At 9:12."),
            ChatMessage::user("thanks"),
        ];

        let prepared = attach_pdf_documents(history, true).await;

        assert_eq!(prepared[1].content, earlier.content);
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_pdf_any_more_is_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pdf(&dir, "ticket.pdf", b"plain text now");
        let history = vec![
            ChatMessage::user("read it"),
            tool_result("File: ticket.pdf", &[pdf_marker(&path)]),
        ];

        let prepared = attach_pdf_documents(history, true).await;

        let parts = parse_native_tool_carrier(&prepared[1].content).unwrap();
        assert!(parts.attachments.is_empty());
        assert!(
            parts
                .text
                .ends_with("was not shown: it is no longer a PDF]"),
            "{}",
            parts.text
        );
    }

    #[tokio::test]
    async fn the_request_budget_keeps_the_newest_pdfs() {
        let dir = tempfile::tempdir().unwrap();
        let mut big = PDF.to_vec();
        big.resize(usize::try_from(MAX_PDF_BYTES).unwrap(), b' ');
        let paths: Vec<String> = (0..3)
            .map(|i| write_pdf(&dir, &format!("big{i}.pdf"), &big))
            .collect();
        let history = vec![
            ChatMessage::user("read them"),
            tool_result("first", &[pdf_marker(&paths[0])]),
            tool_result("second", &[pdf_marker(&paths[1])]),
            tool_result("third", &[pdf_marker(&paths[2])]),
        ];

        let prepared = attach_pdf_documents(history, true).await;

        let sent: Vec<usize> = prepared[1..]
            .iter()
            .map(|message| parse_native_tool_carrier(&message.content).unwrap())
            .map(|parts| parts.attachments.len())
            .collect();
        assert_eq!(sent, [0, 1, 1]);
        let first = parse_native_tool_carrier(&prepared[1].content).unwrap();
        assert!(
            first.text.contains("as many PDF bytes as it can"),
            "{}",
            first.text
        );
    }

    #[tokio::test]
    async fn other_attachments_keep_their_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pdf(&dir, "ticket.pdf", PDF);
        let image = RenderedMarker {
            target: "/tmp/shot.png".to_string(),
            kind: MarkerKind::Image,
        };
        let history = vec![
            ChatMessage::user("read it"),
            tool_result("both", &[image.clone(), pdf_marker(&path)]),
        ];

        let prepared = attach_pdf_documents(history, true).await;

        let parts = parse_native_tool_carrier(&prepared[1].content).unwrap();
        assert_eq!(parts.attachments[0], image);
        assert_eq!(parts.attachments[1].kind, MarkerKind::Pdf);
        assert!(pdf_data_uri_payload(&parts.attachments[1].target).is_some());
    }

    #[tokio::test]
    async fn a_prompt_mode_result_never_carries_the_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_pdf(&dir, "ticket.pdf", PDF);
        let carrier = render_prompt_tool_carrier("File: ticket.pdf", &[pdf_marker(&path)]);
        let history = vec![ChatMessage::user("read it"), ChatMessage::user(carrier)];

        let prepared = attach_pdf_documents(history, true).await;

        assert!(!prepared[1].content.contains("data:application/pdf"));
        assert!(
            prepared[1]
                .content
                .contains("was not shown: this model cannot read PDF documents"),
            "{}",
            prepared[1].content
        );
    }
}
