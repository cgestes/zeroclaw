//! A PDF read with `file_read` reaches a model that reads PDFs as a document
//! for the turn that read it, and only that turn.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use base64::Engine as _;
use parking_lot::Mutex;
use zeroclaw_api::media::MarkerKind;
use zeroclaw_api::tool_carrier::parse_native_tool_carrier;
use zeroclaw_memory::Memory;
use zeroclaw_providers::{ChatMessage, ChatRequest, ChatResponse, ModelProvider, ToolCall};

use crate::agent::Agent;
use crate::agent::dispatcher::NativeToolDispatcher;
use crate::observability::Observer;
use crate::security::SecurityPolicy;

const PDF: &[u8] = b"%PDF-1.4\n\x80\x00\xFF\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";

/// Asks for `ticket.pdf` on the first call of each user turn, answers after
/// the result, and records every request it is sent.
struct ReadsTicket {
    reads_pdf: bool,
    requests: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
}

#[async_trait]
impl ModelProvider for ReadsTicket {
    fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
        zeroclaw_api::model_provider::ProviderCapabilities {
            native_tool_calling: true,
            ..Default::default()
        }
    }

    fn supports_pdf_input(&self, _model: &str) -> bool {
        self.reads_pdf
    }

    async fn chat_with_system(
        &self,
        _system: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        Ok(String::new())
    }

    async fn chat(
        &self,
        request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        self.requests.lock().push(request.messages.to_vec());
        let asks_for_ticket = request
            .messages
            .last()
            .is_some_and(|message| message.role == "user" && message.content.contains("train"));
        Ok(if asks_for_ticket {
            ChatResponse {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "read-1".into(),
                    name: "file_read".into(),
                    arguments: r#"{"path": "ticket.pdf"}"#.into(),
                    extra_content: None,
                }],
                usage: None,
                reasoning_content: None,
            }
        } else {
            ChatResponse {
                text: Some("At 9:12.".into()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            }
        })
    }
}

impl zeroclaw_api::attribution::Attributable for ReadsTicket {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Provider(zeroclaw_api::attribution::ProviderKind::Model(
            zeroclaw_api::attribution::ModelProviderKind::Custom,
        ))
    }
    fn alias(&self) -> &str {
        "reads-ticket"
    }
}

/// Two user turns with a ticket in the workspace: the first reads it, the
/// second does not. Returns every request the model was sent.
async fn two_turns(reads_pdf: bool) -> (tempfile::TempDir, Vec<Vec<ChatMessage>>) {
    let workspace = tempfile::tempdir().expect("tempdir");
    std::fs::write(workspace.path().join("ticket.pdf"), PDF).expect("write pdf");

    let requests = Arc::new(Mutex::new(Vec::new()));
    let security = Arc::new(SecurityPolicy {
        workspace_dir: workspace.path().to_path_buf(),
        ..SecurityPolicy::default()
    });
    let memory_config = zeroclaw_config::schema::MemoryConfig {
        backend: "none".into(),
        ..zeroclaw_config::schema::MemoryConfig::default()
    };
    let memory: Arc<dyn Memory> = Arc::from(
        zeroclaw_memory::create_memory(&memory_config, workspace.path(), None)
            .expect("memory creation should succeed"),
    );
    let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
    let mut agent = Agent::builder()
        .model_provider(Box::new(ReadsTicket {
            reads_pdf,
            requests: Arc::clone(&requests),
        }))
        .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
            vec![Box::new(crate::tools::file_read::FileReadTool::new(
                security,
            ))],
        ))
        .memory(memory)
        .observer(observer)
        .tool_dispatcher(Box::new(NativeToolDispatcher))
        .workspace_dir(workspace.path().to_path_buf())
        .approval_manager(Some(Arc::new(
            crate::approval::ApprovalManager::for_non_interactive(
                &zeroclaw_config::schema::RiskProfileConfig {
                    auto_approve: vec!["*".to_string()],
                    ..Default::default()
                },
            ),
        )))
        .build()
        .expect("agent builds");

    agent
        .turn("what time is the train?")
        .await
        .expect("first turn");
    agent.turn("thanks").await.expect("second turn");

    let requests = requests.lock().clone();
    (workspace, requests)
}

/// The `file_read` result in a request, opened at its fixed position.
fn file_read_result(request: &[ChatMessage]) -> zeroclaw_api::tool_carrier::CarrierParts {
    request
        .iter()
        .find(|message| message.role == "tool")
        .and_then(|message| parse_native_tool_carrier(&message.content))
        .unwrap_or_else(|| panic!("no file_read result in {request:?}"))
}

#[tokio::test]
async fn a_model_that_reads_pdfs_gets_the_document_for_that_turn_only() {
    let (_workspace, requests) = two_turns(true).await;
    assert_eq!(requests.len(), 3, "ask, answer, then the second turn");

    let read = file_read_result(&requests[1]);
    assert_eq!(read.attachments.len(), 1, "{:?}", read.attachments);
    assert_eq!(read.attachments[0].kind, MarkerKind::Pdf);
    let payload = zeroclaw_providers::pdf_input::pdf_data_uri_payload(&read.attachments[0].target)
        .expect("the PDF is sent as a data URI");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .unwrap(),
        PDF
    );

    let next_turn = file_read_result(&requests[2]);
    assert!(
        next_turn.attachments.is_empty(),
        "the next turn does not send the PDF again: {:?}",
        next_turn.attachments
    );
    assert!(
        requests[2]
            .iter()
            .all(|message| !message.content.contains("data:application/pdf")),
        "no PDF bytes in the next turn's request"
    );
}

#[tokio::test]
async fn a_model_that_cannot_read_pdfs_is_told_so() {
    let (_workspace, requests) = two_turns(false).await;

    let read = file_read_result(&requests[1]);
    assert!(read.attachments.is_empty(), "{:?}", read.attachments);
    assert!(
        read.text
            .ends_with("was not shown: this model cannot read PDF documents]"),
        "{}",
        read.text
    );
    assert!(
        requests
            .iter()
            .flatten()
            .all(|message| !message.content.contains("data:application/pdf")),
        "no PDF bytes are ever sent"
    );
}

/// The provider an agent gets for `anthropic.default`, wrappers included,
/// reads PDFs, so the turn sends them.
#[test]
fn a_configured_anthropic_provider_reads_pdfs() {
    let config: zeroclaw_config::schema::Config = toml::from_str(
        r#"
schema_version = 4
[providers.models.anthropic.default]
model = "claude-opus-5-5"
api_key = "test-key"
"#,
    )
    .expect("config parses");

    let (provider, _, model, _) =
        crate::agent::agent::build_session_model_provider(&config, "anthropic.default", None)
            .expect("provider builds");

    assert!(provider.supports_pdf_input(&model));
}
