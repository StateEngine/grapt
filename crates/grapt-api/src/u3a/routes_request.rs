//! Bounded decoding of authenticated HTTP requests into the typed application port.

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;

use super::request_body::{body, fork_body, image_prompt_body};
use super::{invalid_request_response, launch_header, location_headers, Endpoint};
use crate::u3a::{
    self as u3a,
    application::ApplicationRequest,
    query::{self, QueryError},
    CompactRequestDto, InterruptRequestDto, PermissionCreateRequestDto, PermissionReplyRequestDto,
    SessionCreateRequestDto, WireId,
};

enum RequestDecode {
    Decoded(Result<ApplicationRequest, Response>),
    Unmatched(Request<Body>),
}

pub(super) async fn request_for(
    endpoint: Endpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let request = match decode_host_and_instructions(endpoint, request).await {
        RequestDecode::Decoded(result) => return result,
        RequestDecode::Unmatched(request) => request,
    };
    let request = match decode_workspace_and_mcp(endpoint, request).await {
        RequestDecode::Decoded(result) => return result,
        RequestDecode::Unmatched(request) => request,
    };
    let request = match decode_catalog(endpoint, request) {
        RequestDecode::Decoded(result) => return result,
        RequestDecode::Unmatched(request) => request,
    };
    let request = match decode_session_config(endpoint, request).await {
        RequestDecode::Decoded(result) => return result,
        RequestDecode::Unmatched(request) => request,
    };
    let request = match decode_session_forms(endpoint, request).await {
        RequestDecode::Decoded(result) => return result,
        RequestDecode::Unmatched(request) => request,
    };
    let request = match decode_session_turns(endpoint, request).await {
        RequestDecode::Decoded(result) => return result,
        RequestDecode::Unmatched(request) => request,
    };
    match decode_permissions(endpoint, request).await {
        RequestDecode::Decoded(result) => result,
        RequestDecode::Unmatched(_) => Err(invalid_request_response("unsupported endpoint")),
    }
}

fn session_only(request: &Request<Body>) -> Result<WireId<grapt_types::SessionId>, QueryError> {
    no_query(request.uri().query())?;
    session_id(request.uri().path())
}

fn mcp_server_name(path: &str, max_len: usize, reject_control: bool) -> Result<String, QueryError> {
    let encoded = path
        .trim_start_matches('/')
        .split('/')
        .nth(2)
        .ok_or(QueryError::InvalidValue { field: "server" })?;
    let server = query::percent_decode(encoded)?;
    if server.is_empty()
        || server.len() > max_len
        || (reject_control && server.chars().any(char::is_control))
    {
        return Err(QueryError::InvalidValue { field: "server" });
    }
    Ok(server.to_owned())
}

async fn decode_host_and_instructions(endpoint: Endpoint, request: Request<Body>) -> RequestDecode {
    let result = match endpoint {
        Endpoint::HostInput => (|| {
            let session = session_only(&request)?;
            let input = message_id(request.uri().path())?;
            Ok(ApplicationRequest::HostControl(
                u3a::HostControlRequest::Input { session, input },
            ))
        })()
        .map_err(query_error_response),
        Endpoint::HostNoticeBinding | Endpoint::HostNotice | Endpoint::HostNativeMailResume => {
            decode_host_control(endpoint, request).await
        }
        Endpoint::SessionCapabilityPut => {
            async {
                let session_id = session_only(&request).map_err(query_error_response)?;
                let request = body::<u3a::SessionCapabilityPutDto>(request).await?;
                Ok(ApplicationRequest::SessionCapabilityPut {
                    session_id,
                    request,
                })
            }
            .await
        }
        Endpoint::InstructionEntryList => session_only(&request)
            .map(ApplicationRequest::InstructionEntryList)
            .map_err(query_error_response),
        Endpoint::InstructionInspect => session_only(&request)
            .map(ApplicationRequest::InstructionInspect)
            .map_err(query_error_response),
        Endpoint::InstructionEntryPut | Endpoint::InstructionEntryRemove => {
            decode_instruction_entry(endpoint, request).await
        }
        _ => return RequestDecode::Unmatched(request),
    };
    RequestDecode::Decoded(result)
}

async fn decode_host_control(
    endpoint: Endpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session = session_only(&request).map_err(query_error_response)?;
    let control = if endpoint == Endpoint::HostNoticeBinding {
        u3a::HostControlRequest::Binding { session }
    } else if endpoint == Endpoint::HostNativeMailResume {
        let request = body::<u3a::NativeMailResumeRequestDto>(request).await?;
        u3a::HostControlRequest::Resume { session, request }
    } else {
        let request = body::<u3a::NativeNoticeRequestDto>(request).await?;
        u3a::HostControlRequest::Notice { session, request }
    };
    Ok(ApplicationRequest::HostControl(control))
}

async fn decode_instruction_entry(
    endpoint: Endpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    let encoded = request
        .uri()
        .path()
        .trim_start_matches('/')
        .split('/')
        .nth(5)
        .ok_or_else(|| query_error_response(QueryError::InvalidValue { field: "key" }))?;
    let raw = query::percent_decode(encoded).map_err(query_error_response)?;
    let key = u3a::InstructionEntryKeyDto::parse(raw)
        .ok_or_else(|| query_error_response(QueryError::InvalidValue { field: "key" }))?;
    if endpoint == Endpoint::InstructionEntryRemove {
        Ok(ApplicationRequest::InstructionEntryRemove { session_id, key })
    } else {
        let request = body::<u3a::InstructionEntryPutDto>(request).await?;
        Ok(ApplicationRequest::InstructionEntryPut {
            session_id,
            key,
            request,
        })
    }
}

async fn decode_workspace_and_mcp(endpoint: Endpoint, request: Request<Body>) -> RequestDecode {
    let raw_query = request.uri().query();
    let result = match endpoint {
        Endpoint::IntegrationList => query::project_current(raw_query)
            .map(ApplicationRequest::IntegrationList)
            .map_err(query_error_response),
        Endpoint::PluginList => query::project_current(raw_query)
            .map(ApplicationRequest::PluginList)
            .map_err(query_error_response),
        Endpoint::WorkspaceDiff => query::project_current(raw_query)
            .map(ApplicationRequest::WorkspaceDiff)
            .map_err(query_error_response),
        Endpoint::WorkspaceWorktree => match query::project_current(raw_query) {
            Ok(query) => body::<u3a::WorkspaceWorktreeRequestDto>(request)
                .await
                .map(|request| ApplicationRequest::WorkspaceWorktree { query, request }),
            Err(error) => Err(query_error_response(error)),
        },
        Endpoint::McpInspect => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpInspect)
            .map_err(query_error_response),
        Endpoint::McpList => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpList)
            .map_err(query_error_response),
        Endpoint::McpConfigurationList => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpConfigurationList)
            .map_err(query_error_response),
        Endpoint::McpResources => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpResources)
            .map_err(query_error_response),
        Endpoint::HookImport => match query::mcp_catalog(raw_query) {
            Ok(query) => body::<u3a::HookImportRequestDto>(request)
                .await
                .map(|request| ApplicationRequest::HookImport { query, request }),
            Err(error) => Err(query_error_response(error)),
        },
        Endpoint::McpAdd
        | Endpoint::McpApproval
        | Endpoint::McpConfiguration
        | Endpoint::McpReconnect
        | Endpoint::McpAuth
        | Endpoint::McpContent => decode_mcp_server_request(endpoint, request).await,
        _ => return RequestDecode::Unmatched(request),
    };
    RequestDecode::Decoded(result)
}

async fn decode_mcp_server_request(
    endpoint: Endpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    let (max_len, reject_control) = if endpoint == Endpoint::McpAdd {
        (1_024, false)
    } else {
        (256, true)
    };
    let server = mcp_server_name(request.uri().path(), max_len, reject_control)
        .map_err(query_error_response)?;
    let query = query::mcp_catalog(raw_query).map_err(query_error_response)?;
    match endpoint {
        Endpoint::McpAdd => Ok(ApplicationRequest::McpAdd {
            server,
            query,
            request: body::<u3a::McpAddRequestDto>(request).await?,
        }),
        Endpoint::McpApproval => Ok(ApplicationRequest::McpApproval { server, query }),
        Endpoint::McpConfiguration => Ok(ApplicationRequest::McpConfiguration {
            server,
            query,
            request: body::<u3a::McpConfigurationRequestDto>(request).await?,
        }),
        Endpoint::McpReconnect => Ok(ApplicationRequest::McpReconnect { server, query }),
        Endpoint::McpAuth => Ok(ApplicationRequest::McpAuth {
            server,
            query,
            request: body::<u3a::McpAuthRequestDto>(request).await?,
        }),
        Endpoint::McpContent => Ok(ApplicationRequest::McpContent {
            server,
            query,
            request: body::<u3a::McpContentRequestDto>(request).await?,
        }),
        _ => Err(invalid_request_response("unsupported MCP endpoint")),
    }
}

fn decode_catalog(endpoint: Endpoint, request: Request<Body>) -> RequestDecode {
    let raw_query = request.uri().query();
    let result = match endpoint {
        Endpoint::ShellList => query::project_current(raw_query)
            .map(ApplicationRequest::ShellList)
            .map_err(query_error_response),
        Endpoint::QuestionRequestList => query::project_current(raw_query)
            .map(ApplicationRequest::QuestionRequestList)
            .map_err(query_error_response),
        Endpoint::FormRequestList => query::project_current(raw_query)
            .map(ApplicationRequest::FormRequestList)
            .map_err(query_error_response),
        Endpoint::ReferenceList => query::project_current(raw_query)
            .map(ApplicationRequest::ReferenceList)
            .map_err(query_error_response),
        Endpoint::CommandInspect => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::CommandInspect)
            .map_err(query_error_response),
        Endpoint::CommandList => query::project_current(raw_query)
            .map(ApplicationRequest::CommandList)
            .map_err(query_error_response),
        Endpoint::SkillList => query::project_current(raw_query)
            .map(ApplicationRequest::SkillList)
            .map_err(query_error_response),
        Endpoint::LocationGet => query::project_current(raw_query)
            .map(ApplicationRequest::LocationGet)
            .map_err(query_error_response),
        Endpoint::ProjectList => no_query(raw_query)
            .map(|()| ApplicationRequest::ProjectList)
            .map_err(query_error_response),
        Endpoint::ProjectCurrent => query::project_current(raw_query)
            .map(ApplicationRequest::ProjectCurrent)
            .map_err(query_error_response),
        Endpoint::ProviderList => query::provider_list(raw_query)
            .map(ApplicationRequest::ProviderList)
            .map_err(query_error_response),
        Endpoint::ModelList => query::model_list(raw_query)
            .map(ApplicationRequest::ModelList)
            .map_err(query_error_response),
        Endpoint::ModelDefault => query::model_default(raw_query)
            .map(ApplicationRequest::ModelDefault)
            .map_err(query_error_response),
        Endpoint::AgentList => query::agent_list(raw_query)
            .map(ApplicationRequest::AgentList)
            .map_err(query_error_response),
        _ => return RequestDecode::Unmatched(request),
    };
    RequestDecode::Decoded(result)
}

async fn decode_session_config(endpoint: Endpoint, request: Request<Body>) -> RequestDecode {
    let raw_query = request.uri().query();
    let result = match endpoint {
        Endpoint::SessionList => query::session_list(raw_query)
            .map(ApplicationRequest::SessionList)
            .map_err(query_error_response),
        Endpoint::SessionActive => no_query(raw_query)
            .map(|()| ApplicationRequest::SessionActive)
            .map_err(query_error_response),
        Endpoint::SessionCreate => {
            // Read the launch header BEFORE the body consumes the request, and
            // refuse an unreadable one rather than defaulting it to a windowed
            // launch: a stated headless mode silently read as interactive would
            // arm the close grace against a Session that was meant to run alone.
            match no_query(raw_query).and_then(|()| launch_header::launch(request.headers())) {
                Ok(launch) => body::<SessionCreateRequestDto>(request)
                    .await
                    .map(|request| ApplicationRequest::SessionCreate { request, launch }),
                Err(error) => Err(query_error_response(error)),
            }
        }
        Endpoint::SessionPresetGet => session_only(&request)
            .map(ApplicationRequest::SessionPresetGet)
            .map_err(query_error_response),
        Endpoint::SessionSandboxWorktreeConfigGet => session_only(&request)
            .map(ApplicationRequest::SessionSandboxWorktreeConfigGet)
            .map_err(query_error_response),
        Endpoint::SessionSubagentModelGet => session_only(&request)
            .map(ApplicationRequest::SessionSubagentModelGet)
            .map_err(query_error_response),
        Endpoint::SessionSubagentModelClear => session_only(&request)
            .map(ApplicationRequest::SessionSubagentModelClear)
            .map_err(query_error_response),
        Endpoint::SessionGet => session_only(&request)
            .map(ApplicationRequest::SessionGet)
            .map_err(query_error_response),
        Endpoint::SessionDelete => session_only(&request)
            .map(ApplicationRequest::SessionDelete)
            .map_err(query_error_response),
        Endpoint::SessionRename
        | Endpoint::SessionAgentSelect
        | Endpoint::SessionModelSelect
        | Endpoint::SessionPresetSelect
        | Endpoint::SessionSandboxWorktreeConfigCreate
        | Endpoint::SessionSubagentModelSet
        | Endpoint::SideQuestion
        | Endpoint::SessionFork => decode_session_config_body(endpoint, request).await,
        _ => return RequestDecode::Unmatched(request),
    };
    RequestDecode::Decoded(result)
}

async fn decode_session_config_body(
    endpoint: Endpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    match endpoint {
        Endpoint::SessionRename => Ok(ApplicationRequest::SessionRename {
            session_id,
            request: body::<u3a::SessionRenameRequestDto>(request).await?,
        }),
        Endpoint::SessionAgentSelect => Ok(ApplicationRequest::SessionAgentSelect {
            session_id,
            request: body::<u3a::SessionAgentSelectDto>(request).await?,
        }),
        Endpoint::SessionModelSelect => Ok(ApplicationRequest::SessionModelSelect {
            session_id,
            request: body::<u3a::SessionModelSelectDto>(request).await?,
        }),
        Endpoint::SessionPresetSelect => Ok(ApplicationRequest::SessionPresetSelect {
            session_id,
            request: body::<u3a::SessionPresetSelectDto>(request).await?,
        }),
        Endpoint::SessionSandboxWorktreeConfigCreate => {
            Ok(ApplicationRequest::SessionSandboxWorktreeConfigCreate {
                session_id,
                request: body::<u3a::SandboxWorktreeConfigRequestDto>(request).await?,
            })
        }
        Endpoint::SessionSubagentModelSet => Ok(ApplicationRequest::SessionSubagentModelSet {
            session_id,
            request: body::<u3a::SessionModelSelectDto>(request).await?,
        }),
        Endpoint::SideQuestion => Ok(ApplicationRequest::SideQuestion {
            session_id,
            request: body::<u3a::SideQuestionRequestDto>(request).await?,
        }),
        Endpoint::SessionFork => Ok(ApplicationRequest::SessionFork {
            session_id,
            request: fork_body(request).await?,
        }),
        _ => Err(invalid_request_response(
            "unsupported session config endpoint",
        )),
    }
}

async fn decode_session_forms(endpoint: Endpoint, request: Request<Body>) -> RequestDecode {
    let result = match endpoint {
        Endpoint::SessionFormList => session_only(&request)
            .map(ApplicationRequest::SessionFormList)
            .map_err(query_error_response),
        Endpoint::SessionPendingList => session_only(&request)
            .map(ApplicationRequest::SessionPendingList)
            .map_err(query_error_response),
        Endpoint::SessionFormCreate => {
            async {
                let session_id = session_only(&request).map_err(query_error_response)?;
                let request = body::<u3a::FormCreateRequestDto>(request).await?;
                Ok(ApplicationRequest::SessionFormCreate {
                    session_id,
                    request,
                })
            }
            .await
        }
        Endpoint::SessionFormGet
        | Endpoint::SessionFormState
        | Endpoint::SessionFormReply
        | Endpoint::SessionFormCancel => decode_form_target(endpoint, request).await,
        _ => return RequestDecode::Unmatched(request),
    };
    RequestDecode::Decoded(result)
}

async fn decode_form_target(
    endpoint: Endpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    let is_global = request
        .uri()
        .path()
        .starts_with("/api/session/global/form/");
    if is_global {
        let query = location_headers::global_form(raw_query, request.headers())
            .map_err(query_error_response)?;
        let form_id = form_id(request.uri().path()).map_err(query_error_response)?;
        return match endpoint {
            Endpoint::SessionFormGet => Ok(ApplicationRequest::GlobalFormGet { form_id, query }),
            Endpoint::SessionFormState => {
                Ok(ApplicationRequest::GlobalFormState { form_id, query })
            }
            Endpoint::SessionFormReply => Ok(ApplicationRequest::GlobalFormReply {
                form_id,
                query,
                request: body::<u3a::FormReplyRequestDto>(request).await?,
            }),
            // Cancel carries no payload in the frozen contract, so it must not
            // read a body: requiring one would refuse the only call a client makes.
            Endpoint::SessionFormCancel => {
                Ok(ApplicationRequest::GlobalFormCancel { form_id, query })
            }
            _ => Err(invalid_request_response("unsupported form endpoint")),
        };
    }
    let session_id = session_only(&request).map_err(query_error_response)?;
    let form_id = form_id(request.uri().path()).map_err(query_error_response)?;
    match endpoint {
        Endpoint::SessionFormGet => Ok(ApplicationRequest::SessionFormGet {
            session_id,
            form_id,
        }),
        Endpoint::SessionFormState => Ok(ApplicationRequest::SessionFormState {
            session_id,
            form_id,
        }),
        Endpoint::SessionFormReply => Ok(ApplicationRequest::SessionFormReply {
            session_id,
            form_id,
            request: body::<u3a::FormReplyRequestDto>(request).await?,
        }),
        Endpoint::SessionFormCancel => Ok(ApplicationRequest::SessionFormCancel {
            session_id,
            form_id,
        }),
        _ => Err(invalid_request_response("unsupported form endpoint")),
    }
}

async fn decode_session_turns(endpoint: Endpoint, request: Request<Body>) -> RequestDecode {
    let result = match endpoint {
        Endpoint::SessionMessages => (|| {
            let session_id = session_id(request.uri().path())?;
            let (query, view) = query::message_list(request.uri().query())?;
            Ok(ApplicationRequest::SessionMessages {
                session_id,
                query,
                view,
            })
        })()
        .map_err(query_error_response),
        Endpoint::SessionMessage => (|| {
            let session_id = session_only(&request)?;
            let message_id = message_id(request.uri().path())?;
            Ok(ApplicationRequest::SessionMessage {
                session_id,
                message_id,
            })
        })()
        .map_err(query_error_response),
        Endpoint::SessionSnapshot => session_only(&request)
            .map(|session_id| ApplicationRequest::SessionSnapshot { session_id })
            .map_err(query_error_response),
        Endpoint::SessionPrompt
        | Endpoint::SessionInterrupt
        | Endpoint::SessionRewindPreview
        | Endpoint::SessionRewind
        | Endpoint::SessionReconcile
        | Endpoint::SessionUndoPreview
        | Endpoint::SessionUndo
        | Endpoint::SessionCompact => decode_session_turn_body(endpoint, request).await,
        _ => return RequestDecode::Unmatched(request),
    };
    RequestDecode::Decoded(result)
}

async fn decode_session_turn_body(
    endpoint: Endpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    match endpoint {
        Endpoint::SessionPrompt => Ok(ApplicationRequest::SessionPrompt {
            session_id,
            request: image_prompt_body(request).await?,
        }),
        Endpoint::SessionInterrupt => Ok(ApplicationRequest::SessionInterrupt {
            session_id,
            request: body::<InterruptRequestDto>(request).await?,
        }),
        Endpoint::SessionRewindPreview => Ok(ApplicationRequest::SessionRewindPreview {
            session_id,
            request: body::<u3a::SessionRewindPreviewRequestDto>(request).await?,
        }),
        Endpoint::SessionRewind => Ok(ApplicationRequest::SessionRewind {
            session_id,
            request: body::<u3a::SessionRewindRequestDto>(request).await?,
        }),
        Endpoint::SessionReconcile => Ok(ApplicationRequest::SessionReconcile {
            session_id,
            request: body::<u3a::SessionReconcileRequestDto>(request).await?,
        }),
        Endpoint::SessionUndoPreview => Ok(ApplicationRequest::SessionUndoPreview {
            session_id,
            request: body::<u3a::SessionUndoPreviewRequestDto>(request).await?,
        }),
        Endpoint::SessionUndo => Ok(ApplicationRequest::SessionUndo {
            session_id,
            request: body::<u3a::SessionUndoRequestDto>(request).await?,
        }),
        Endpoint::SessionCompact => Ok(ApplicationRequest::SessionCompact {
            session_id,
            request: body::<CompactRequestDto>(request).await?,
        }),
        _ => Err(invalid_request_response("unsupported turn endpoint")),
    }
}

async fn decode_permissions(endpoint: Endpoint, request: Request<Body>) -> RequestDecode {
    let raw_query = request.uri().query();
    let result = match endpoint {
        Endpoint::PermissionList => query::permission_list(raw_query)
            .map(ApplicationRequest::PermissionList)
            .map_err(query_error_response),
        Endpoint::SandboxGrantList => session_only(&request)
            .map(ApplicationRequest::SandboxGrantList)
            .map_err(query_error_response),
        Endpoint::SandboxGrantRevoke => {
            async {
                let session = session_only(&request).map_err(query_error_response)?;
                let request = body::<u3a::SandboxGrantDto>(request).await?;
                Ok(ApplicationRequest::SandboxGrantRevoke { session, request })
            }
            .await
        }
        Endpoint::PermissionSavedList => query::saved_permission_project(raw_query)
            .map(ApplicationRequest::PermissionSavedList)
            .map_err(query_error_response),
        Endpoint::SessionPermissionCreate => {
            async {
                let session_id = session_only(&request).map_err(query_error_response)?;
                let request = body::<PermissionCreateRequestDto>(request).await?;
                Ok(ApplicationRequest::SessionPermissionCreate {
                    session_id,
                    request,
                })
            }
            .await
        }
        Endpoint::SessionPermissionList => session_only(&request)
            .map(ApplicationRequest::SessionPermissionList)
            .map_err(query_error_response),
        Endpoint::SessionPermissionGet => (|| {
            let session_id = session_only(&request)?;
            let request_id = permission_id(request.uri().path())?;
            Ok(ApplicationRequest::SessionPermissionGet {
                session_id,
                request_id,
            })
        })()
        .map_err(query_error_response),
        Endpoint::SessionPermissionReply => {
            async {
                let session_id = session_only(&request).map_err(query_error_response)?;
                let request_id =
                    permission_id(request.uri().path()).map_err(query_error_response)?;
                let request = body::<PermissionReplyRequestDto>(request).await?;
                Ok(ApplicationRequest::SessionPermissionReply {
                    session_id,
                    request_id,
                    request,
                })
            }
            .await
        }
        _ => return RequestDecode::Unmatched(request),
    };
    RequestDecode::Decoded(result)
}

fn no_query(raw: Option<&str>) -> Result<(), QueryError> {
    if raw.is_none_or(str::is_empty) {
        Ok(())
    } else {
        Err(QueryError::UnknownField)
    }
}

fn session_id(path: &str) -> Result<WireId<grapt_types::SessionId>, QueryError> {
    let Some(encoded) = path.trim_start_matches('/').split('/').nth(2) else {
        return Err(QueryError::InvalidValue { field: "sessionID" });
    };
    let decoded = query::percent_decode(encoded)?;
    WireId::parse(decoded).ok_or(QueryError::InvalidValue { field: "sessionID" })
}

fn form_id(path: &str) -> Result<WireId<grapt_types::FormId>, QueryError> {
    let Some(encoded) = path.trim_start_matches('/').split('/').nth(4) else {
        return Err(QueryError::InvalidValue { field: "formID" });
    };
    let decoded = query::percent_decode(encoded)?;
    WireId::parse(decoded).ok_or(QueryError::InvalidValue { field: "formID" })
}

fn message_id(path: &str) -> Result<WireId<grapt_types::MessageId>, QueryError> {
    let Some(encoded) = path.trim_start_matches('/').split('/').nth(4) else {
        return Err(QueryError::InvalidValue { field: "messageID" });
    };
    let decoded = query::percent_decode(encoded)?;
    WireId::parse(decoded).ok_or(QueryError::InvalidValue { field: "messageID" })
}

fn permission_id(path: &str) -> Result<WireId<grapt_types::PermissionId>, QueryError> {
    let Some(encoded) = path.trim_start_matches('/').split('/').nth(4) else {
        return Err(QueryError::InvalidValue { field: "requestID" });
    };
    let decoded = query::percent_decode(encoded)?;
    WireId::parse(decoded).ok_or(QueryError::InvalidValue { field: "requestID" })
}

fn query_error_response(_error: QueryError) -> Response {
    invalid_request_response("invalid query")
}
