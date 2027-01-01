// Copyright 2026 Alexey Chernyshov
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

mod params;

use std::sync::Arc;

use crate::{
    auth::{AuthManager, SyncTokenSource},
    client::GrampsClient,
    config::Config,
    tools::{create, delete, get, media, merge, query, search, update},
    upload::{self, UploadLinks, UploadTarget},
};
use base64::Engine as _;
use http::request::Parts;
use params::{
    CreateCitationInput, CreateEventInput, CreateFamilyInput, CreateMediaInput, CreateNoteInput,
    CreatePersonInput, CreatePlaceInput, CreateRepositoryInput, CreateSourceInput, CreateTagInput,
    CreateUploadLinkInput, DeleteObjectInput, GetMediaFileInput, GetObjectInput,
    GetUploadStatusInput, HandleInput, HandlePairInput, ListObjectsInput, MergeFamilyInput,
    MergeInput, MergePersonInput, ObjectTypeInput, ProfileSection, QueryObjectInput,
    ReplaceMediaFileInput, SearchInput, UpdateInput,
};
use rmcp::{
    handler::server::{
        tool::{ToolCallContext, ToolRouter},
        wrapper::Parameters,
    },
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode,
        Implementation, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
        ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
        ResourceContents, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    tool, tool_handler, tool_router, ErrorData as McpError, RoleServer, ServerHandler,
};

#[derive(Clone)]
pub struct GrampsMcpServer {
    /// The single service-account client (legacy/stdio mode). `None` in OAuth
    /// mode, where every request instead carries its own per-user client via
    /// `RequestContext.extensions` — see `client_for`.
    client: Option<GrampsClient>,
    tools: ToolRouter<Self>,
    readonly: bool,
    /// One-time upload links. `None` hides `UPLOAD_TOOLS`: over stdio (no HTTP
    /// server to upload to), in read-only mode, and over HTTP when the server
    /// doesn't know its public URL — see `with_upload_links`.
    uploads: Option<UploadLinks>,
}

impl GrampsMcpServer {
    pub fn new(config: Config) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("gramps-web-mcp-rs/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let mut tools = Self::tool_router();
        if config.gramps_readonly {
            for name in WRITE_TOOLS {
                tools.disable_route(*name);
            }
        }
        for name in UPLOAD_TOOLS {
            tools.disable_route(*name);
        }
        let client = if let Some(token) = config.gramps_sync_token {
            let auth = SyncTokenSource::new(config.gramps_api_url.clone(), token, http.clone());
            Some(GrampsClient::new(
                config.gramps_api_url,
                Arc::new(auth),
                config.mcp_max_media_bytes,
                http,
            ))
        } else {
            match (config.gramps_username, config.gramps_password) {
                (Some(username), Some(password)) => {
                    let auth = AuthManager::new(
                        config.gramps_api_url.clone(),
                        username,
                        password,
                        http.clone(),
                    );
                    Some(GrampsClient::new(
                        config.gramps_api_url,
                        Arc::new(auth),
                        config.mcp_max_media_bytes,
                        http,
                    ))
                }
                _ => None,
            }
        };
        Ok(Self {
            client,
            tools,
            readonly: config.gramps_readonly,
            uploads: None,
        })
    }

    /// Publishes `UPLOAD_TOOLS`, backed by `links`. Only the HTTP transport
    /// calls this (`app::build_app`), with the same `links` its upload route
    /// consumes tickets from. A no-op in read-only mode.
    pub fn with_upload_links(mut self, links: UploadLinks) -> Self {
        if !self.readonly {
            for name in UPLOAD_TOOLS {
                self.tools.enable_route(name);
            }
            self.uploads = Some(links);
        }
        self
    }

    /// Resolves the Gramps identity for the current call: the per-request
    /// client an OAuth middleware attached to the request (see
    /// `oauth::identity_middleware`), falling back to the single
    /// service-account client in legacy/stdio mode.
    fn client_for(&self, context: &RequestContext<RoleServer>) -> Result<GrampsClient, McpError> {
        if let Some(client) = context
            .extensions
            .get::<Parts>()
            .and_then(|parts| parts.extensions.get::<GrampsClient>())
        {
            return Ok(client.clone());
        }
        self.client.clone().ok_or_else(|| {
            McpError::internal_error(
                "no Gramps identity available for this request (OAuth mode is enabled but no \
                 authenticated client was attached)",
                None,
            )
        })
    }
}

const WRITE_TOOLS: &[&str] = &[
    "create_citation",
    "create_media",
    "create_tag",
    "create_event",
    "create_family",
    "create_note",
    "create_person",
    "create_place",
    "create_repository",
    "create_source",
    "update_citation",
    "update_event",
    "update_family",
    "update_media",
    "update_note",
    "update_person",
    "update_place",
    "update_repository",
    "update_source",
    "update_tag",
    "replace_media_file",
    "create_upload_link",
    "delete_object",
    "merge_citation",
    "merge_event",
    "merge_family",
    "merge_media",
    "merge_note",
    "merge_person",
    "merge_place",
    "merge_repository",
    "merge_source",
];

/// Tools that only exist with one-time upload links (see `with_upload_links`):
/// hidden unless the HTTP transport enabled them, whatever `WRITE_TOOLS` says.
const UPLOAD_TOOLS: &[&str] = &["create_upload_link", "get_upload_status"];

fn ok_json(v: serde_json::Value) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string_pretty(&v).unwrap_or_default();
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn api_err(e: impl std::fmt::Display) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::error(vec![ContentBlock::text(
        e.to_string(),
    )]))
}

/// `get::ReadOptions::profile` wants plain strings (it's below the typed `ProfileSection`
/// enum, like `object_type.as_endpoint()`), so convert once at this boundary.
fn profile_strings(profile: Option<Vec<ProfileSection>>) -> Option<Vec<String>> {
    profile.map(|sections| sections.iter().map(|s| s.as_str().to_string()).collect())
}

#[tool_router]
impl GrampsMcpServer {
    // ── Search ──────────────────────────────────────────────────────────────

    #[tool(description = "\
Find genealogy records by name or keyword — this is the tool to use for \
\"find a person\", \"look up a family\", \"search for a place\", etc. \
Full-text search across the whole database. \
Set `object_type` to narrow results to a specific type (a quoted string, e.g. \"person\"), \
or omit to search across all types. \
Use `page`/`pagesize` to paginate large result sets (default page=1, pagesize=20).")]
    async fn search(
        &self,
        Parameters(SearchInput {
            query,
            object_type,
            page,
            pagesize,
        }): Parameters<SearchInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        search::search(
            &client,
            &query,
            object_type.map(|t| t.as_str()),
            page,
            pagesize,
        )
        .await
        .map_or_else(api_err, ok_json)
    }

    // ── Get ─────────────────────────────────────────────────────────────────

    #[tool(
        description = "Get the native Gramps filter rule reference for list_objects's \
`rules` field: the generic {function, invert, rules} shape, the recommended `MatchesQuery` \
(GOQL) rule, and how to discover the full rule catalog via get_filter_rules. \
Call this before writing a `rules` filter."
    )]
    async fn get_rules_reference(&self) -> Result<CallToolResult, McpError> {
        Ok(CallToolResult::success(vec![ContentBlock::text(
            RULES_REFERENCE,
        )]))
    }

    #[tool(description = "\
Get the live catalog of native Gramps filter rules for one object type — name, \
description, and parameter types for every rule usable in list_objects's `rules` field \
(including `MatchesQuery`, a GOQL expression). Call this when get_rules_reference's \
MatchesQuery/GOQL isn't expressive enough and you need a rule from Gramps' own catalog \
(e.g. date-range or relationship rules). `object_type` is required, as a quoted string: \
\"person\", \"family\", \"event\", \"place\", \"note\", \"citation\", \"source\", \"media\", \
or \"repository\" (not \"tag\" — it has no rule catalog upstream).")]
    async fn get_filter_rules(
        &self,
        Parameters(ObjectTypeInput { object_type }): Parameters<ObjectTypeInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        let Some(object_type) = object_type else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "`object_type` is required. Specify one of: \
                 \"person\", \"family\", \"event\", \"place\", \"note\", \"citation\", \"source\", \"media\", \"repository\"",
            )]));
        };
        get::get_filter_rules(&client, object_type.as_endpoint())
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(description = "\
Get one already-identified genealogy object, by `handle` or `gramps_id` (exactly one \
required; `gramps_id` isn't supported for \"tag\" — tags have no Gramps ID, use `handle`). \
`object_type` is always required, as a quoted string: \"person\", \"family\", \"event\", \
\"place\", \"note\", \"citation\", \"source\", \"media\", \"repository\", or \"tag\". \
To find objects you don't already have a handle/gramps_id for, use `search`, `list_objects`, \
or `query_object` instead.")]
    async fn get_object(
        &self,
        Parameters(GetObjectInput {
            object_type,
            handle,
            gramps_id,
            keys,
            strip,
            profile,
        }): Parameters<GetObjectInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        let Some(object_type) = object_type else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "`object_type` is required. Specify one of: \
                 \"person\", \"family\", \"event\", \"place\", \"note\", \"citation\", \"source\", \"media\", \"repository\", \"tag\"",
            )]));
        };
        let endpoint = object_type.as_endpoint();
        let lookup = match get::resolve_object_lookup(endpoint, handle, gramps_id) {
            Ok(lookup) => lookup,
            Err(msg) => return Ok(CallToolResult::error(vec![ContentBlock::text(msg)])),
        };
        let profile = profile_strings(profile);
        let opts = get::ReadOptions {
            keys: keys.as_deref(),
            strip,
            profile: profile.as_deref(),
        };
        get::get_object(&client, endpoint, lookup, opts)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(description = "\
Browse or filter a collection of genealogy objects using native Gramps `rules` (e.g. \
relationship, ancestor/descendant, or tag-based rules — call get_rules_reference for \
syntax), or just page through all objects of a type when `rules` is omitted. \
`object_type` is always required, as a quoted string: \"person\", \"family\", \"event\", \
\"place\", \"note\", \"citation\", \"source\", \"media\", \"repository\", or \"tag\". \
Use `page`/`pagesize` to paginate (default page=1, pagesize=20).")]
    async fn list_objects(
        &self,
        Parameters(ListObjectsInput {
            object_type,
            rules,
            page,
            pagesize,
            keys,
            strip,
            profile,
            handles,
            sort,
        }): Parameters<ListObjectsInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        let Some(object_type) = object_type else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "`object_type` is required. Specify one of: \
                 \"person\", \"family\", \"event\", \"place\", \"note\", \"citation\", \"source\", \"media\", \"repository\", \"tag\"",
            )]));
        };
        let endpoint = object_type.as_endpoint();
        if let Err(msg) = get::validate_handles(
            handles.as_deref(),
            rules.as_ref(),
            page,
            pagesize,
            sort.as_deref(),
        ) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(msg)]));
        }
        let profile = profile_strings(profile);
        let opts = get::ReadOptions {
            keys: keys.as_deref(),
            strip,
            profile: profile.as_deref(),
        };
        let query = get::CollectionQuery {
            rules: rules.as_ref(),
            page,
            pagesize,
            handles: handles.as_deref(),
            sort: sort.as_deref(),
            ..Default::default()
        };
        get::get_object_collection(&client, endpoint, query, opts)
            .await
            .map_err(|e| get::hint_unknown_sort_key(e, sort.as_deref()))
            .map_or_else(api_err, ok_json)
    }

    #[tool(
        description = "Get the GOQL (Gramps Object Query Language) reference: syntax, \
operators, column paths, and the full query_object body (select/order_by/limit/after/count). \
Call this before writing a where_expr."
    )]
    async fn get_goql_reference(&self) -> Result<CallToolResult, McpError> {
        Ok(CallToolResult::success(vec![ContentBlock::text(
            GOQL_REFERENCE,
        )]))
    }

    #[tool(description = "\
Fast structured query — filter/sort/page a collection of one object type via a SQL-compiled \
backend (POST .../query/). `where_expr` is the same GOQL language as list_objects's \
`rules: {\"name\": \"MatchesQuery\", ...}`, but this tool also gives you `select` (pick \
columns), `order_by`, and efficient `after`-cursor pagination (from the previous response's \
`next_after`) instead of page/pagesize. `object_type` is required, as a quoted string: \
\"person\", \"family\", \"event\", \"place\", \"note\", \"citation\", \"source\", \"media\", \
\"repository\", or \"tag\". Call get_goql_reference for `where_expr` syntax; fall back to \
list_objects + `rules` when you need to combine multiple native Gramps rules.")]
    async fn query_object(
        &self,
        Parameters(QueryObjectInput {
            object_type,
            select,
            where_expr,
            order_by,
            limit,
            after,
            count,
        }): Parameters<QueryObjectInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        let Some(object_type) = object_type else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "`object_type` is required. Specify one of: \
                 \"person\", \"family\", \"event\", \"place\", \"note\", \"citation\", \"source\", \"media\", \"repository\", \"tag\"",
            )]));
        };
        let order_by = order_by.map(|specs| {
            specs
                .into_iter()
                .map(|s| {
                    serde_json::json!({
                        "column": s.column,
                        "direction": s.direction.unwrap_or_else(|| "asc".into()),
                    })
                })
                .collect::<Vec<_>>()
        });
        query::query_object(
            &client,
            object_type.as_endpoint(),
            select,
            where_expr,
            order_by,
            limit,
            after,
            count,
        )
        .await
        .map_or_else(api_err, ok_json)
    }

    #[tool(description = "Get the most direct relationship path between two people")]
    async fn get_relations(
        &self,
        Parameters(HandlePairInput { handle1, handle2 }): Parameters<HandlePairInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        get::get_relations(&client, &handle1, &handle2)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(description = "Get chronological event timeline for a person")]
    async fn get_person_timeline(
        &self,
        Parameters(HandleInput { handle }): Parameters<HandleInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        get::get_person_timeline(&client, &handle)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(description = "Get chronological event timeline for a family")]
    async fn get_family_timeline(
        &self,
        Parameters(HandleInput { handle }): Parameters<HandleInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        get::get_family_timeline(&client, &handle)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(description = "Get the time span between two events (e.g. birth and death)")]
    async fn get_event_span(
        &self,
        Parameters(HandlePairInput { handle1, handle2 }): Parameters<HandlePairInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        get::get_event_span(&client, &handle1, &handle2)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(description = "Get tree-level statistics and metadata")]
    async fn get_tree_info(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        get::get_tree_info(&client)
            .await
            .map_or_else(api_err, ok_json)
    }

    // ── Create ──────────────────────────────────────────────────────────────

    #[tool(
        description = "Create a new person. Provide first_name and/or surname. Gender values: 0=female, 1=male, 2=unknown, 3=other."
    )]
    async fn create_person(
        &self,
        Parameters(CreatePersonInput {
            first_name,
            surname,
            gender,
        }): Parameters<CreatePersonInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        use crate::models::person::{CreatePersonRequest, PersonName, Surname};

        let surname_list = surname
            .map(|s| {
                vec![Surname {
                    surname: Some(s),
                    ..Default::default()
                }]
            })
            .unwrap_or_default();

        let primary_name = Some(PersonName {
            first_name,
            surname_list,
            name_type: Some("Birth Name".into()),
            ..Default::default()
        });

        let req = CreatePersonRequest {
            primary_name,
            gender,
            ..Default::default()
        };

        create::create_person(&client, req)
            .await
            .map_or_else(api_err, |handle| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Created person with handle: {handle}"
                ))]))
            })
    }

    #[tool(description = "Create a new family linking father and/or mother by their handles")]
    async fn create_family(
        &self,
        Parameters(CreateFamilyInput {
            father_handle,
            mother_handle,
        }): Parameters<CreateFamilyInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        use crate::models::family::CreateFamilyRequest;

        let req = CreateFamilyRequest {
            father_handle,
            mother_handle,
            ..Default::default()
        };

        create::create_family(&client, req)
            .await
            .map_or_else(api_err, |handle| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Created family with handle: {handle}"
                ))]))
            })
    }

    #[tool(description = "Create a new event (birth, death, marriage, etc.)")]
    async fn create_event(
        &self,
        Parameters(CreateEventInput {
            event_type,
            description,
            date,
            date_text,
            place_handle,
        }): Parameters<CreateEventInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        use crate::models::{event::CreateEventRequest, GrampsDate};

        let date = if let Some([d, m, y]) = date {
            Some(GrampsDate {
                dateval: Some(serde_json::json!([d, m, y, false])),
                ..Default::default()
            })
        } else {
            date_text.map(|text| GrampsDate {
                text: Some(text),
                ..Default::default()
            })
        };

        let req = CreateEventRequest {
            event_type: Some(serde_json::json!(event_type)),
            description,
            date,
            place: place_handle,
            ..Default::default()
        };

        create::create_event(&client, req)
            .await
            .map_or_else(api_err, |handle| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Created event with handle: {handle}"
                ))]))
            })
    }

    #[tool(description = "Create a new place record")]
    async fn create_place(
        &self,
        Parameters(CreatePlaceInput { title, place_type }): Parameters<CreatePlaceInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        use crate::models::place::{CreatePlaceRequest, PlaceName};

        let req = CreatePlaceRequest {
            title: Some(title.clone()),
            name: Some(PlaceName {
                value: Some(title),
                ..Default::default()
            }),
            place_type: place_type.map(|t| serde_json::json!(t)),
            ..Default::default()
        };

        create::create_place(&client, req)
            .await
            .map_or_else(api_err, |handle| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Created place with handle: {handle}"
                ))]))
            })
    }

    #[tool(description = "Create a new source record")]
    async fn create_source(
        &self,
        Parameters(CreateSourceInput {
            title,
            author,
            pubinfo,
        }): Parameters<CreateSourceInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        use crate::models::source::CreateSourceRequest;

        let req = CreateSourceRequest {
            title: Some(title),
            author,
            pubinfo,
            ..Default::default()
        };

        create::create_source(&client, req)
            .await
            .map_or_else(api_err, |handle| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Created source with handle: {handle}"
                ))]))
            })
    }

    #[tool(description = "Create a new tag with a name, optional color (hex) and priority")]
    async fn create_tag(
        &self,
        Parameters(CreateTagInput {
            name,
            color,
            priority,
        }): Parameters<CreateTagInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        create::create_tag(&client, &name, color.as_deref(), priority)
            .await
            .map_or_else(api_err, |handle| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Created tag with handle: {handle}"
                ))]))
            })
    }

    #[tool(description = "Create a new citation linking a source by handle")]
    async fn create_citation(
        &self,
        Parameters(CreateCitationInput {
            source_handle,
            page,
        }): Parameters<CreateCitationInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        create::create_citation(&client, &source_handle, page.as_deref())
            .await
            .map_or_else(api_err, |handle| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Created citation with handle: {handle}"
                ))]))
            })
    }

    #[tool(description = "Create a new repository record")]
    async fn create_repository(
        &self,
        Parameters(CreateRepositoryInput { name, repo_type }): Parameters<CreateRepositoryInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        create::create_repository(&client, &name, repo_type.as_deref())
            .await
            .map_or_else(api_err, |handle| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Created repository with handle: {handle}"
                ))]))
            })
    }

    #[tool(description = "Create a text note")]
    async fn create_note(
        &self,
        Parameters(CreateNoteInput { text, note_type }): Parameters<CreateNoteInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        create::create_note(&client, &text, note_type.as_deref())
            .await
            .map_or_else(api_err, |handle| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Created note with handle: {handle}"
                ))]))
            })
    }

    #[tool(description = "\
Create a media record from a file already on the Gramps server (provide path), \
by downloading from a URL (provide url), or by uploading bytes from the MCP client \
itself (provide data_base64 — the only option for a file that only exists in the \
client's own workspace).")]
    async fn create_media(
        &self,
        Parameters(CreateMediaInput {
            path,
            url,
            data_base64,
            description,
            mime,
            is_private,
        }): Parameters<CreateMediaInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        match (path.as_deref(), url.as_deref(), data_base64.as_deref()) {
            (_, _, Some(data_base64)) => {
                let bytes = match base64::engine::general_purpose::STANDARD.decode(data_base64) {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                            "data_base64 is not valid base64: {e}"
                        ))]))
                    }
                };
                media::create_media_from_bytes(
                    &client,
                    bytes,
                    description.as_deref(),
                    mime.as_deref(),
                    is_private,
                )
                .await
                .map_or_else(api_err, |handle| {
                    Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                        "Created media with handle: {handle}"
                    ))]))
                })
            }
            (_, Some(url), None) => {
                create::create_media_from_url(&client, url, description.as_deref(), mime.as_deref())
                    .await
                    .map_or_else(api_err, |handle| {
                        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                            "Created media with handle: {handle}"
                        ))]))
                    })
            }
            (Some(path), None, None) => create::create_media_from_path(
                &client,
                path,
                description.as_deref(),
                mime.as_deref(),
            )
            .await
            .map_or_else(api_err, |handle| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Created media with handle: {handle}"
                ))]))
            }),
            (None, None, None) => Ok(CallToolResult::error(vec![ContentBlock::text(
                "Exactly one of path, url, or data_base64 must be provided",
            )])),
        }
    }

    #[tool(description = "\
Read back the binary content of a media object, size-limited, with MD5 and SHA-256 \
for verifying it against a local original. Private media is refused unless \
allow_private is explicitly set.")]
    async fn get_media_file(
        &self,
        Parameters(GetMediaFileInput {
            handle,
            max_bytes,
            allow_private,
        }): Parameters<GetMediaFileInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        media::get_media_file(&client, &handle, max_bytes, allow_private.unwrap_or(false))
            .await
            .map_or_else(api_err, |file| {
                let summary = serde_json::json!({
                    "handle": handle,
                    "mime": file.mime,
                    "size_bytes": file.size_bytes,
                    "md5": file.md5,
                    "sha256": file.sha256,
                });
                let blob = base64::engine::general_purpose::STANDARD.encode(&file.bytes);
                Ok(CallToolResult::success(vec![
                    ContentBlock::text(summary.to_string()),
                    ContentBlock::resource(
                        ResourceContents::blob(blob, format!("gramps://media/{handle}/file"))
                            .with_mime_type(file.mime.clone()),
                    ),
                ]))
            })
    }

    #[tool(description = "\
Replace the binary file of an existing Media object in place, preserving its handle, \
ID, privacy, description and all references to it. The declared mime (if any) is \
cross-checked against the file's actual content.")]
    async fn replace_media_file(
        &self,
        Parameters(ReplaceMediaFileInput {
            handle,
            data_base64,
            mime,
            expected_md5,
            expected_sha256,
        }): Parameters<ReplaceMediaFileInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        let bytes = match base64::engine::general_purpose::STANDARD.decode(&data_base64) {
            Ok(bytes) => bytes,
            Err(e) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "data_base64 is not valid base64: {e}"
                ))]))
            }
        };
        media::replace_media_file(
            &client,
            &handle,
            bytes,
            mime.as_deref(),
            expected_md5.as_deref(),
            expected_sha256.as_deref(),
        )
        .await
        .map_or_else(api_err, |summary| {
            Ok(CallToolResult::success(vec![ContentBlock::text(
                serde_json::json!({
                    "handle": handle,
                    "mime": summary.mime,
                    "size_bytes": summary.size_bytes,
                    "md5": summary.md5,
                    "sha256": summary.sha256,
                })
                .to_string(),
            )]))
        })
    }

    #[tool(description = "\
Get a one-time link to upload a local file straight over HTTP (e.g. with curl) instead \
of sending it as data_base64 — the way to add a file too large to write out as text. The \
upload creates a media record, or replaces the file of `replace_handle`. Returns the URL \
(valid once, for a few minutes), the size limit and a curl command; the upload's own \
response carries the new handle.")]
    async fn create_upload_link(
        &self,
        Parameters(CreateUploadLinkInput {
            description,
            mime,
            is_private,
            replace_handle,
        }): Parameters<CreateUploadLinkInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        let Some(links) = &self.uploads else {
            return api_err("upload links are not enabled on this server");
        };
        let target = UploadTarget {
            description,
            mime,
            is_private,
            replace_handle,
        };
        upload::create_link(links, client, target)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(description = "\
Check what became of a link from create_upload_link: pending, uploading, done (with the \
media handle), failed (with the reason) or expired. Use it when the upload's own response \
was lost, before uploading the same file again.")]
    async fn get_upload_status(
        &self,
        Parameters(GetUploadStatusInput { ticket }): Parameters<GetUploadStatusInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        let Some(links) = &self.uploads else {
            return api_err("upload links are not enabled on this server");
        };
        upload::link_status(links, &client, &ticket)
            .await
            .map_or_else(api_err, ok_json)
    }

    // ── Update ──────────────────────────────────────────────────────────────

    #[tool(
        description = "Update an existing person: data is a JSON Merge Patch, RFC 7396 — pass only \
changed fields (see server instructions)."
    )]
    async fn update_person(
        &self,
        Parameters(UpdateInput { handle, data }): Parameters<UpdateInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        update::update_person(&client, &handle, &data)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(
        description = "Update an existing family: data is a JSON Merge Patch, RFC 7396 — pass only \
changed fields (see server instructions)."
    )]
    async fn update_family(
        &self,
        Parameters(UpdateInput { handle, data }): Parameters<UpdateInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        update::update_family(&client, &handle, &data)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(
        description = "Update an existing event: data is a JSON Merge Patch, RFC 7396 — pass only \
changed fields (see server instructions)."
    )]
    async fn update_event(
        &self,
        Parameters(UpdateInput { handle, data }): Parameters<UpdateInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        update::update_event(&client, &handle, &data)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(
        description = "Update an existing place: data is a JSON Merge Patch, RFC 7396 — pass only \
changed fields (see server instructions)."
    )]
    async fn update_place(
        &self,
        Parameters(UpdateInput { handle, data }): Parameters<UpdateInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        update::update_place(&client, &handle, &data)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(
        description = "Update an existing source: data is a JSON Merge Patch, RFC 7396 — pass only \
changed fields (see server instructions)."
    )]
    async fn update_source(
        &self,
        Parameters(UpdateInput { handle, data }): Parameters<UpdateInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        update::update_source(&client, &handle, &data)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(
        description = "Update an existing citation: data is a JSON Merge Patch, RFC 7396 — pass \
only changed fields (see server instructions)."
    )]
    async fn update_citation(
        &self,
        Parameters(UpdateInput { handle, data }): Parameters<UpdateInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        update::update_citation(&client, &handle, &data)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(
        description = "Update an existing repository: data is a JSON Merge Patch, RFC 7396 — pass \
only changed fields (see server instructions)."
    )]
    async fn update_repository(
        &self,
        Parameters(UpdateInput { handle, data }): Parameters<UpdateInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        update::update_repository(&client, &handle, &data)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(
        description = "Update an existing note: data is a JSON Merge Patch, RFC 7396 — pass only \
changed fields (see server instructions)."
    )]
    async fn update_note(
        &self,
        Parameters(UpdateInput { handle, data }): Parameters<UpdateInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        update::update_note(&client, &handle, &data)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(
        description = "Update an existing tag: data is a JSON Merge Patch, RFC 7396 — pass only \
changed fields (see server instructions)."
    )]
    async fn update_tag(
        &self,
        Parameters(UpdateInput { handle, data }): Parameters<UpdateInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        update::update_tag(&client, &handle, &data)
            .await
            .map_or_else(api_err, ok_json)
    }

    #[tool(
        description = "Update an existing media object's metadata: data is a JSON Merge Patch, RFC \
7396 — pass only changed fields (see server instructions). To replace the \
underlying file itself, use replace_media_file instead."
    )]
    async fn update_media(
        &self,
        Parameters(UpdateInput { handle, data }): Parameters<UpdateInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        update::update_media(&client, &handle, &data)
            .await
            .map_or_else(api_err, ok_json)
    }

    // ── Delete ──────────────────────────────────────────────────────────────

    #[tool(description = "\
Delete an object by handle. `object_type` is required, as a quoted string: \
\"person\", \"family\", \"event\", \"place\", \"note\", \"citation\", \"source\", \"media\", \"repository\", or \"tag\".")]
    async fn delete_object(
        &self,
        Parameters(DeleteObjectInput {
            object_type,
            handle,
        }): Parameters<DeleteObjectInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        let Some(object_type) = object_type else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "`object_type` is required. Specify one of: \
                 \"person\", \"family\", \"event\", \"place\", \"note\", \"citation\", \"source\", \"media\", \"repository\", \"tag\"",
            )]));
        };
        delete::delete_object(&client, object_type.as_endpoint(), &handle)
            .await
            .map_or_else(api_err, |_| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Deleted {} {handle}",
                    object_type.as_str()
                ))]))
            })
    }

    // ── Merge ───────────────────────────────────────────────────────────────

    #[tool(description = "\
Merge two people: survivor_handle is kept, duplicate_handle is deleted. \
Set family_merger=true (default) to also merge their families.")]
    async fn merge_person(
        &self,
        Parameters(MergePersonInput {
            survivor_handle,
            duplicate_handle,
            family_merger,
        }): Parameters<MergePersonInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        merge::merge_person(
            &client,
            &survivor_handle,
            &duplicate_handle,
            family_merger.unwrap_or(true),
        )
        .await
        .map_or_else(api_err, |_| {
            Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Merged person {duplicate_handle} into {survivor_handle}"
            ))]))
        })
    }

    #[tool(description = "\
Merge two families: survivor_handle is kept, duplicate_handle is deleted. \
Optionally specify which father/mother handle to keep.")]
    async fn merge_family(
        &self,
        Parameters(MergeFamilyInput {
            survivor_handle,
            duplicate_handle,
            phoenix_father_handle,
            phoenix_mother_handle,
        }): Parameters<MergeFamilyInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        merge::merge_family(
            &client,
            &survivor_handle,
            &duplicate_handle,
            phoenix_father_handle.as_deref(),
            phoenix_mother_handle.as_deref(),
        )
        .await
        .map_or_else(api_err, |_| {
            Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Merged family {duplicate_handle} into {survivor_handle}"
            ))]))
        })
    }

    #[tool(
        description = "Merge two citations: survivor_handle is kept, duplicate_handle is deleted"
    )]
    async fn merge_citation(
        &self,
        Parameters(MergeInput {
            survivor_handle,
            duplicate_handle,
        }): Parameters<MergeInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        merge::merge_citation(&client, &survivor_handle, &duplicate_handle)
            .await
            .map_or_else(api_err, |_| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Merged citation {duplicate_handle} into {survivor_handle}"
                ))]))
            })
    }

    #[tool(description = "Merge two events: survivor_handle is kept, duplicate_handle is deleted")]
    async fn merge_event(
        &self,
        Parameters(MergeInput {
            survivor_handle,
            duplicate_handle,
        }): Parameters<MergeInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        merge::merge_event(&client, &survivor_handle, &duplicate_handle)
            .await
            .map_or_else(api_err, |_| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Merged event {duplicate_handle} into {survivor_handle}"
                ))]))
            })
    }

    #[tool(
        description = "Merge two media objects: survivor_handle is kept, duplicate_handle is deleted"
    )]
    async fn merge_media(
        &self,
        Parameters(MergeInput {
            survivor_handle,
            duplicate_handle,
        }): Parameters<MergeInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        merge::merge_media(&client, &survivor_handle, &duplicate_handle)
            .await
            .map_or_else(api_err, |_| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Merged media {duplicate_handle} into {survivor_handle}"
                ))]))
            })
    }

    #[tool(description = "Merge two notes: survivor_handle is kept, duplicate_handle is deleted")]
    async fn merge_note(
        &self,
        Parameters(MergeInput {
            survivor_handle,
            duplicate_handle,
        }): Parameters<MergeInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        merge::merge_note(&client, &survivor_handle, &duplicate_handle)
            .await
            .map_or_else(api_err, |_| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Merged note {duplicate_handle} into {survivor_handle}"
                ))]))
            })
    }

    #[tool(description = "Merge two places: survivor_handle is kept, duplicate_handle is deleted")]
    async fn merge_place(
        &self,
        Parameters(MergeInput {
            survivor_handle,
            duplicate_handle,
        }): Parameters<MergeInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        merge::merge_place(&client, &survivor_handle, &duplicate_handle)
            .await
            .map_or_else(api_err, |_| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Merged place {duplicate_handle} into {survivor_handle}"
                ))]))
            })
    }

    #[tool(
        description = "Merge two repositories: survivor_handle is kept, duplicate_handle is deleted"
    )]
    async fn merge_repository(
        &self,
        Parameters(MergeInput {
            survivor_handle,
            duplicate_handle,
        }): Parameters<MergeInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        merge::merge_repository(&client, &survivor_handle, &duplicate_handle)
            .await
            .map_or_else(api_err, |_| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Merged repository {duplicate_handle} into {survivor_handle}"
                ))]))
            })
    }

    #[tool(description = "Merge two sources: survivor_handle is kept, duplicate_handle is deleted")]
    async fn merge_source(
        &self,
        Parameters(MergeInput {
            survivor_handle,
            duplicate_handle,
        }): Parameters<MergeInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.client_for(&context)?;
        merge::merge_source(&client, &survivor_handle, &duplicate_handle)
            .await
            .map_or_else(api_err, |_| {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Merged source {duplicate_handle} into {survivor_handle}"
                ))]))
            })
    }
}

#[tool_handler]
impl ServerHandler for GrampsMcpServer {
    fn get_info(&self) -> ServerConfig {
        let mut instructions = INSTRUCTIONS.to_string();
        instructions.push_str(if self.readonly {
            READONLY_NOTICE
        } else {
            WRITE_GUIDANCE
        });
        if self.uploads.is_some() {
            instructions.push_str(UPLOAD_GUIDANCE);
        }
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_instructions(instructions)
        .with_server_info(
            Implementation::new("gramps-web-mcp", env!("CARGO_PKG_VERSION")).with_description(
                "MCP server for accessing genealogy data via the Gramps Web API.",
            ),
        )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let goql_resource = Resource::new("gramps://goql-reference", "goql-reference")
            .with_title("GOQL Reference")
            .with_description(
                "Gramps Object Query Language syntax for query_object's where_expr, plus the \
                 full query body (select/order_by/limit/after/count)",
            )
            .with_mime_type("text/markdown");
        let rules_resource = Resource::new("gramps://rules-reference", "rules-reference")
            .with_title("Rules Reference")
            .with_description(
                "Native Gramps filter rule syntax for list_objects's `rules` field, including \
                 the recommended MatchesQuery (GOQL) rule",
            )
            .with_mime_type("text/markdown");
        Ok(ListResourcesResult::with_all_items(vec![
            goql_resource,
            rules_resource,
        ]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        if request.uri == "gramps://goql-reference" {
            return Ok(ReadResourceResult::new(vec![ResourceContents::text(
                GOQL_REFERENCE,
                "gramps://goql-reference",
            )])
            .into());
        }
        if request.uri == "gramps://rules-reference" {
            return Ok(ReadResourceResult::new(vec![ResourceContents::text(
                RULES_REFERENCE,
                "gramps://rules-reference",
            )])
            .into());
        }
        Err(McpError::resource_not_found(
            format!("Unknown resource: {}", request.uri),
            None,
        ))
    }

    // WORKAROUND: Claude Desktop does not recognise JSON Schema draft 2020-12
    // (produced by schemars 1.x / rmcp 1.7) and silently hides all tools in
    // the chat UI when it encounters it.  We patch every inputSchema on the fly:
    //   1. Replace the $schema URI with the draft-07 declaration.
    //   2. Replace boolean sub-schemas (draft-06+: `true` / `false`) with their
    //      object equivalents (`{}` / `{"not":{}}`), which draft-07 requires.
    //   3. Rename "$defs" to "definitions" and update "$ref" paths accordingly.
    //      draft-07 uses "definitions"; "$defs" is 2019-09+. Without this,
    //      $ref resolution fails silently and enum constraints are lost.
    //
    // Track: https://github.com/modelcontextprotocol/rust-sdk/issues/326
    // Remove this override (and fix_schema below) once Claude Desktop supports
    // draft 2020-12, or once rmcp adds a built-in compatibility shim.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools = self
            .tools
            .list_all()
            .into_iter()
            .map(|mut tool| {
                let schema = std::sync::Arc::make_mut(&mut tool.input_schema);
                schema.insert(
                    "$schema".into(),
                    "http://json-schema.org/draft-07/schema#".into(),
                );
                if let Some(defs) = schema.remove("$defs") {
                    schema.insert("definitions".into(), defs);
                }
                schema.values_mut().for_each(fix_schema);
                tool
            })
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        match self
            .tools
            .call(ToolCallContext::new(self, request, context))
            .await
        {
            Err(e) if e.code == ErrorCode::INVALID_PARAMS => {
                Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "Invalid parameters: {}",
                    e.message
                ))])
                .into())
            }
            other => other,
        }
    }
}

const GOQL_REFERENCE: &str = include_str!("resources/goql_reference.md");
const RULES_REFERENCE: &str = include_str!("resources/rules_reference.md");
const INSTRUCTIONS: &str = include_str!("resources/instructions.md");

const WRITE_GUIDANCE: &str = "\nBefore merge_* or delete_object, show the user what will \
change and wait for confirmation. Prefer merge_* over delete_object + create for duplicate \
records. When adding a fact (event, name, attribute), attach a source or citation if one is \
available.";

const READONLY_NOTICE: &str = "\nThis server is in read-only mode: create/update/delete/merge \
tools are not published. If asked to change data, say so instead of retrying a write call.";

const UPLOAD_GUIDANCE: &str = "\nTo attach a file from your own machine, prefer \
create_upload_link (then send the file with the curl command it returns) over create_media's \
or replace_media_file's data_base64, which only suits small files.";

// See the WORKAROUND comment on list_tools above.
fn fix_schema(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Bool(true) => *v = serde_json::json!({}),
        serde_json::Value::Bool(false) => *v = serde_json::json!({"not": {}}),
        serde_json::Value::String(s) if s.starts_with("#/$defs/") => {
            *s = s.replacen("#/$defs/", "#/definitions/", 1);
        }
        serde_json::Value::Object(m) => m.values_mut().for_each(fix_schema),
        serde_json::Value::Array(arr) => arr.iter_mut().for_each(fix_schema),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_are_non_empty() {
        assert!(!INSTRUCTIONS.trim().is_empty());
        assert!(!WRITE_GUIDANCE.trim().is_empty());
        assert!(!READONLY_NOTICE.trim().is_empty());
        assert!(!UPLOAD_GUIDANCE.trim().is_empty());
    }

    /// Every name in `WRITE_TOOLS`/`UPLOAD_TOOLS` must be a real tool: a typo
    /// there would silently leave the tool published in read-only or stdio mode.
    #[test]
    fn hidden_tool_lists_only_name_real_tools() {
        let real_tools: std::collections::HashSet<String> = GrampsMcpServer::tool_router()
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        for name in WRITE_TOOLS.iter().chain(UPLOAD_TOOLS) {
            assert!(real_tools.contains(*name), "`{name}` is not a tool");
        }
        for name in ["create_upload_link", "create_media", "replace_media_file"] {
            assert!(
                UPLOAD_GUIDANCE.contains(name) && real_tools.contains(name),
                "UPLOAD_GUIDANCE should mention the real tool `{name}`"
            );
        }
    }

    /// Catches drift if a tool named here gets renamed and the instructions
    /// text isn't updated to match.
    #[test]
    fn instructions_only_mention_real_tool_names() {
        let real_tools: std::collections::HashSet<String> = GrampsMcpServer::tool_router()
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();

        let full_text = format!("{INSTRUCTIONS}{WRITE_GUIDANCE}{READONLY_NOTICE}");
        for name in [
            "search",
            "query_object",
            "get_goql_reference",
            "get_rules_reference",
            "get_object",
            "list_objects",
            "delete_object",
        ] {
            assert!(
                full_text.contains(name),
                "expected instructions to mention `{name}`"
            );
            assert!(
                real_tools.contains(name),
                "instructions mention `{name}`, but no such tool exists — rename drift?"
            );
        }

        // `merge_*` is referenced as a family (wildcard), not a literal tool name.
        assert!(
            real_tools.iter().any(|t| t.starts_with("merge_")),
            "instructions reference a `merge_*` family that no longer exists"
        );
    }
}
