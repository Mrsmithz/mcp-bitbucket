use super::{Bitbucket, RequestKind};
use crate::domain::{
    CreateSnippetInput, CreatedSnippet, GetSnippetFileInput, GetSnippetInput, ListSnippetsInput,
    Page, Snippet, SnippetFile, SnippetFileContent, SnippetFileInput, SnippetRole, ToolError,
    UpdateSnippetInput,
};
use reqwest::{Method, Response, StatusCode, header, multipart};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use url::Url;

const MAX_FILES: usize = 10;
const MAX_FILE_BYTES: usize = 256_000;
const MAX_TOTAL_BYTES: usize = 500_000;
const MAX_PAGE_ITEMS: usize = 50;
const MAX_REVISION: usize = 40;
const MAX_ID: usize = 128;
const MAX_NEXT_URL: usize = 8192;

#[derive(Clone)]
pub(super) struct SnippetCursor {
    role: Option<SnippetRole>,
    next: Url,
}

#[derive(Deserialize)]
struct WirePage {
    values: Vec<WireSnippet>,
    next: Option<String>,
}

#[derive(Deserialize)]
struct WireSnippet {
    title: Option<String>,
    is_private: bool,
    links: WireLinks,
    files: Option<BTreeMap<String, Value>>,
}

#[derive(Deserialize)]
struct WireIdentity {
    links: WireLinks,
}

#[derive(Deserialize)]
struct WireLinks {
    #[serde(rename = "self")]
    self_link: WireHref,
}

#[derive(Deserialize)]
struct WireHref {
    href: String,
}

impl SnippetRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Contributor => "contributor",
            Self::Member => "member",
        }
    }
}

impl Bitbucket {
    pub async fn list_snippets(
        &self,
        input: ListSnippetsInput,
    ) -> Result<Page<Snippet>, ToolError> {
        let endpoint = self.snippets_url()?;
        let (url, role) = if let Some(token) = input.page.as_deref() {
            let cursor = self.snippet_cursors.get(token).ok_or_else(|| {
                ToolError::Invalid("page is invalid or expired; restart snippet listing".into())
            })?;
            if input.role.is_some() && input.role != cursor.role {
                return Err(ToolError::Invalid(
                    "page belongs to a different snippet role".into(),
                ));
            }
            (cursor.next, cursor.role)
        } else {
            (with_role(endpoint.clone(), input.role), input.role)
        };

        let page: WirePage = self.snippet_json(&url).await?;
        if page.values.len() > MAX_PAGE_ITEMS {
            return Err(ToolError::Malformed);
        }
        let values = page
            .values
            .into_iter()
            .map(|snippet| snippet.into_domain(&endpoint, None))
            .collect::<Result<_, _>>()?;
        let next_page = page
            .next
            .map(|value| {
                let next = snippet_link(&value)?;
                validate_next_url(&endpoint, &url, &next, role)?;
                self.snippet_cursors.insert(SnippetCursor {
                    role,
                    next: with_role(next, role),
                })
            })
            .transpose()?;
        Ok(Page {
            values,
            next_page,
            truncated: false,
        })
    }

    pub async fn get_snippet(&self, input: GetSnippetInput) -> Result<Snippet, ToolError> {
        validate_id(&input.snippet_id)?;
        let url = self.snippet_url(&input.snippet_id, None)?;
        let wire: WireSnippet = self.snippet_json(&url).await?;
        wire.into_domain(&self.snippets_url()?, Some(&input.snippet_id))
    }

    pub async fn get_snippet_file(
        &self,
        input: GetSnippetFileInput,
    ) -> Result<SnippetFileContent, ToolError> {
        validate_id(&input.snippet_id)?;
        validate_file_path(&input.path)?;
        let revision = if let Some(revision) = input.revision {
            parse_revision(&revision)?.to_owned()
        } else {
            let snippet = self
                .get_snippet(GetSnippetInput {
                    snippet_id: input.snippet_id.clone(),
                })
                .await?;
            if !snippet.files.iter().any(|file| file.name == input.path) {
                return Err(ToolError::Invalid(
                    "path is not a file in this snippet".into(),
                ));
            }
            snippet.revision.ok_or_else(|| {
                ToolError::Invalid("snippet has no unambiguous file revision".into())
            })?
        };
        let url = self.snippet_file_url(&input.snippet_id, &revision, &input.path)?;
        let response = self.snippet_get(&url).await?;
        if response.headers().contains_key(header::CONTENT_RANGE)
            || response
                .headers()
                .get_all(header::CONTENT_TYPE)
                .iter()
                .any(binary_media_type)
        {
            return Err(ToolError::Malformed);
        }
        let bytes = Self::bounded_body(response, RequestKind::Read).await?;
        let content = String::from_utf8(bytes).map_err(|_| ToolError::Malformed)?;
        if !is_text(&content) {
            return Err(ToolError::Malformed);
        }
        Ok(SnippetFileContent {
            snippet_id: input.snippet_id,
            path: input.path,
            revision,
            content,
        })
    }

    pub async fn create_snippet(
        &self,
        input: CreateSnippetInput,
    ) -> Result<CreatedSnippet, ToolError> {
        validate_title(&input.title)?;
        validate_files(&input.files)?;
        let endpoint = self.snippets_url()?;
        let form = multipart::Form::new()
            .text("title", input.title)
            .text("is_private", "true");
        let response = self
            .send_snippet_form(Method::POST, endpoint.clone(), form, input.files)
            .await?;
        expect_write_status(response.status(), StatusCode::CREATED)?;
        let location_id = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .filter(|location| safe_link_syntax(location))
            .and_then(|location| endpoint.join(location).ok())
            .and_then(|url| snippet_identity(&endpoint, &url).ok());
        let body_id = Self::bounded_body(response, RequestKind::Mutation)
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice::<WireIdentity>(&bytes).ok())
            .and_then(|wire| snippet_link(&wire.links.self_link.href).ok())
            .and_then(|url| snippet_identity(&endpoint, &url).ok());
        if matches!((&location_id, &body_id), (Some(a), Some(b)) if a != b) {
            return Err(ToolError::OutcomeUnknown);
        }
        let id = location_id.or(body_id).ok_or(ToolError::OutcomeUnknown)?;
        Ok(CreatedSnippet { id })
    }

    pub async fn update_snippet(&self, input: UpdateSnippetInput) -> Result<Snippet, ToolError> {
        validate_id(&input.snippet_id)?;
        if input.title.is_none() && input.files.is_none() {
            return Err(ToolError::Invalid(
                "provide a title or at least one file".into(),
            ));
        }
        if let Some(title) = &input.title {
            validate_title(title)?;
        }
        let supplied = if let Some(files) = &input.files {
            validate_files(files)?;
            let supplied = input.revision.as_deref().ok_or_else(|| {
                ToolError::Invalid("file update requires the current revision".into())
            })?;
            Some(parse_revision(supplied)?)
        } else {
            None
        };
        let current = self
            .get_snippet(GetSnippetInput {
                snippet_id: input.snippet_id.clone(),
            })
            .await?;
        if !current.is_private {
            return Err(ToolError::Invalid(
                "only private snippets can be updated".into(),
            ));
        }
        let response = if let (Some(files), Some(supplied)) = (input.files, supplied) {
            let discovered = current.revision.as_deref().ok_or_else(|| {
                ToolError::Invalid("file update requires an unambiguous current revision".into())
            })?;
            if !supplied.eq_ignore_ascii_case(discovered) {
                return Err(ToolError::Invalid(
                    "snippet changed; re-read it and retry with the current revision".into(),
                ));
            }
            let url = self.snippet_url(&input.snippet_id, Some(discovered))?;
            let mut form = multipart::Form::new();
            if let Some(title) = input.title {
                form = form.text("title", title);
            }
            let response = self
                .send_snippet_form(Method::PUT, url, form, files)
                .await?;
            if response.status() == StatusCode::METHOD_NOT_ALLOWED {
                return Err(ToolError::Invalid(
                    "snippet changed; re-read it before retrying".into(),
                ));
            }
            response
        } else {
            let url = self.snippet_url(&input.snippet_id, None)?;
            self.send(
                Method::PUT,
                url,
                Some(json!({"title": input.title})),
                RequestKind::Mutation,
            )
            .await?
        };
        expect_write_status(response.status(), StatusCode::OK)?;
        let bytes = Self::bounded_body(response, RequestKind::Mutation).await?;
        let wire: WireSnippet =
            serde_json::from_slice(&bytes).map_err(|_| ToolError::OutcomeUnknown)?;
        let updated = wire
            .into_domain(&self.snippets_url()?, Some(&input.snippet_id))
            .map_err(|_| ToolError::OutcomeUnknown)?;
        if !updated.is_private {
            return Err(ToolError::OutcomeUnknown);
        }
        Ok(updated)
    }

    async fn snippet_get(&self, url: &Url) -> Result<Response, ToolError> {
        let response = self
            .send_once(&Method::GET, url, None, RequestKind::Read)
            .await?;
        let status = response.status();
        if status.is_redirection() {
            return Err(ToolError::UnsafeNavigation);
        }
        if status == StatusCode::OK {
            Ok(response)
        } else if status.is_success() {
            Err(ToolError::Malformed)
        } else {
            Err(ToolError::Rejected(status.as_u16()))
        }
    }

    async fn snippet_json<T: DeserializeOwned>(&self, url: &Url) -> Result<T, ToolError> {
        let bytes = Self::bounded_body(self.snippet_get(url).await?, RequestKind::Read).await?;
        serde_json::from_slice(&bytes).map_err(|_| ToolError::Malformed)
    }

    fn snippets_url(&self) -> Result<Url, ToolError> {
        self.url(&["snippets", self.config.workspace.0.as_str()])
    }

    fn snippet_url(&self, id: &str, revision: Option<&str>) -> Result<Url, ToolError> {
        let mut url = self.snippets_url()?;
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| ToolError::UnsafeNavigation)?;
        segments.push(id);
        if let Some(revision) = revision {
            segments.push(revision);
        }
        drop(segments);
        Ok(url)
    }

    fn snippet_file_url(&self, id: &str, revision: &str, path: &str) -> Result<Url, ToolError> {
        let mut url = self.snippet_url(id, Some(revision))?;
        url.path_segments_mut()
            .map_err(|_| ToolError::UnsafeNavigation)?
            .push("files")
            .extend(path.split('/'));
        Ok(url)
    }

    async fn send_snippet_form(
        &self,
        method: Method,
        url: Url,
        mut form: multipart::Form,
        files: Vec<SnippetFileInput>,
    ) -> Result<Response, ToolError> {
        for file in files {
            let part = multipart::Part::text(file.content)
                .file_name(file.name)
                .mime_str("text/plain; charset=utf-8")
                .map_err(|_| ToolError::OutcomeUnknown)?;
            form = form.part("file", part);
        }
        self.http
            .request(method, url)
            .header(header::AUTHORIZATION, &self.config.auth)
            .header(header::ACCEPT, "application/json")
            .multipart(form)
            .send()
            .await
            .map_err(|_| ToolError::OutcomeUnknown)
    }
}

impl WireSnippet {
    fn into_domain(self, endpoint: &Url, expected_id: Option<&str>) -> Result<Snippet, ToolError> {
        let id = snippet_identity(endpoint, &snippet_link(&self.links.self_link.href)?)?;
        if expected_id.is_some_and(|expected| expected != id) {
            return Err(ToolError::Malformed);
        }
        let mut files = Vec::new();
        let mut revisions = HashSet::new();
        for (name, file) in self.files.unwrap_or_default() {
            validate_file_path(&name).map_err(|_| ToolError::Malformed)?;
            let sha = file
                .pointer("/links/self/href")
                .and_then(Value::as_str)
                .and_then(|href| snippet_link(href).ok())
                .and_then(|url| file_link_revision(endpoint, &url, &id, &name).ok());
            revisions.insert(sha);
            files.push(SnippetFile { name });
        }
        let revision = if revisions.len() == 1 {
            revisions.into_iter().next().flatten()
        } else {
            None
        };
        Ok(Snippet {
            id,
            title: self.title,
            is_private: self.is_private,
            files,
            revision,
        })
    }
}

fn expect_write_status(status: StatusCode, expected: StatusCode) -> Result<(), ToolError> {
    if status == expected {
        Ok(())
    } else if status.is_client_error() {
        Err(ToolError::Rejected(status.as_u16()))
    } else {
        Err(ToolError::OutcomeUnknown)
    }
}

fn snippet_link(value: &str) -> Result<Url, ToolError> {
    if !safe_link_syntax(value)
        || !value
            .split_once("://")
            .is_some_and(|(_, rest)| !rest.starts_with('/'))
    {
        return Err(ToolError::Malformed);
    }
    Url::parse(value).map_err(|_| ToolError::Malformed)
}

fn safe_link_syntax(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_NEXT_URL
        && value.trim() == value
        && !value.bytes().any(|b| b.is_ascii_control() || b == b'\\')
        && value
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .split('/')
            .all(|part| {
                let decoded = decode_segment(part);
                decoded.is_ok_and(|part| part != "." && part != "..")
            })
}

fn same_origin(endpoint: &Url, url: &Url) -> bool {
    url.origin() == endpoint.origin() && url.username().is_empty() && url.password().is_none()
}

fn snippet_suffix<'a>(endpoint: &Url, url: &'a Url) -> Result<&'a str, ToolError> {
    if !same_origin(endpoint, url) || url.query().is_some() || url.fragment().is_some() {
        return Err(ToolError::Malformed);
    }
    url.path()
        .strip_prefix(endpoint.path())
        .and_then(|suffix| suffix.strip_prefix('/'))
        .ok_or(ToolError::Malformed)
}

fn snippet_identity(endpoint: &Url, url: &Url) -> Result<String, ToolError> {
    let id = decode_segment(snippet_suffix(endpoint, url)?)?;
    validate_id(&id).map_err(|_| ToolError::Malformed)?;
    Ok(id)
}

fn file_link_revision(
    endpoint: &Url,
    url: &Url,
    id: &str,
    name: &str,
) -> Result<String, ToolError> {
    let suffix: Vec<_> = snippet_suffix(endpoint, url)?.split('/').collect();
    if suffix.len() < 4 || suffix[2] != "files" || decode_segment(suffix[0])? != id {
        return Err(ToolError::Malformed);
    }
    let sha = parse_revision(suffix[1]).map_err(|_| ToolError::Malformed)?;
    for (actual, expected) in suffix[3..].iter().zip(name.split('/')) {
        if decode_segment(actual)? != expected {
            return Err(ToolError::Malformed);
        }
    }
    if suffix.len() - 3 != name.split('/').count() {
        return Err(ToolError::Malformed);
    }
    Ok(sha.to_ascii_lowercase())
}

fn decode_segment(segment: &str) -> Result<String, ToolError> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes
                .get(index + 1..index + 3)
                .ok_or(ToolError::Malformed)?;
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return Err(ToolError::Malformed);
            }
            let hex = std::str::from_utf8(hex).map_err(|_| ToolError::Malformed)?;
            decoded.push(u8::from_str_radix(hex, 16).map_err(|_| ToolError::Malformed)?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| ToolError::Malformed)
}

fn validate_next_url(
    endpoint: &Url,
    current: &Url,
    next: &Url,
    role: Option<SnippetRole>,
) -> Result<(), ToolError> {
    if !same_origin(endpoint, next) || next.path() != endpoint.path() || next.fragment().is_some() {
        return Err(ToolError::Malformed);
    }
    let mut seen = HashSet::new();
    for (key, value) in next.query_pairs() {
        if !seen.insert(key.clone()) {
            return Err(ToolError::Malformed);
        }
        match key.as_ref() {
            "page" | "after" | "before" | "cursor" if !value.is_empty() && value.len() <= 4096 => {}
            "pagelen" if value.parse::<u8>().is_ok_and(|n| (1..=100).contains(&n)) => (),
            "role" if role.is_some_and(|role| role.as_str() == value) => (),
            _ => return Err(ToolError::Malformed),
        }
    }
    let paging = paging_state(next);
    if paging.is_empty() || paging == paging_state(current) {
        return Err(ToolError::Malformed);
    }
    Ok(())
}

fn paging_state(url: &Url) -> HashMap<String, String> {
    url.query_pairs()
        .filter(|(key, _)| matches!(key.as_ref(), "page" | "after" | "before" | "cursor"))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

fn with_role(mut url: Url, role: Option<SnippetRole>) -> Url {
    if let Some(role) = role
        && !url.query_pairs().any(|(key, _)| key == "role")
    {
        url.query_pairs_mut().append_pair("role", role.as_str());
    }
    url
}

fn validate_id(id: &str) -> Result<(), ToolError> {
    if id.is_empty()
        || id.len() > MAX_ID
        || id == "."
        || id == ".."
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_~.".contains(&b))
    {
        return Err(ToolError::Invalid(
            "snippet_id must be a safe opaque ID".into(),
        ));
    }
    Ok(())
}

fn parse_revision(revision: &str) -> Result<&str, ToolError> {
    if revision.len() != MAX_REVISION || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ToolError::Invalid(
            "revision must be a 40-character hexadecimal SHA".into(),
        ));
    }
    Ok(revision)
}

fn validate_file_path(path: &str) -> Result<(), ToolError> {
    if path.is_empty()
        || path.len() > 512
        || path.contains('\\')
        || path.bytes().any(|byte| byte.is_ascii_control())
        || path
            .as_bytes()
            .windows(3)
            .any(|part| part[0] == b'%' && part[1..].iter().all(u8::is_ascii_hexdigit))
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(ToolError::Invalid(
            "path must contain safe relative filename segments".into(),
        ));
    }
    Ok(())
}

fn validate_title(title: &str) -> Result<(), ToolError> {
    if title.trim().is_empty() || title.len() > 500 || title.bytes().any(|b| b.is_ascii_control()) {
        return Err(ToolError::Invalid(
            "title must be nonblank and at most 500 bytes".into(),
        ));
    }
    Ok(())
}

fn is_text(value: &str) -> bool {
    value
        .chars()
        .all(|c| !c.is_control() || matches!(c, '\t' | '\r' | '\n' | '\u{c}'))
}

fn binary_media_type(header: &header::HeaderValue) -> bool {
    let Ok(value) = header.to_str() else {
        return true;
    };
    let media_type = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media_type.ends_with("+xml") {
        return false;
    }
    ["image/", "video/", "audio/", "font/", "multipart/"]
        .iter()
        .any(|prefix| media_type.starts_with(prefix))
        || matches!(
            media_type.as_str(),
            "application/pdf" | "application/zip" | "application/gzip" | "application/wasm"
        )
}

fn validate_files(files: &[SnippetFileInput]) -> Result<(), ToolError> {
    if files.is_empty() || files.len() > MAX_FILES {
        return Err(ToolError::Invalid(
            "files must contain between 1 and 10 files".into(),
        ));
    }
    let mut names = HashSet::new();
    let mut total = 0;
    for file in files {
        validate_file_path(&file.name)?;
        if file.name.contains(['/', '"']) {
            return Err(ToolError::Invalid(
                "snippet filenames must be safe basenames".into(),
            ));
        }
        if !names.insert(&file.name) {
            return Err(ToolError::Invalid("file names must be unique".into()));
        }
        if file.content.len() > MAX_FILE_BYTES || !is_text(&file.content) {
            return Err(ToolError::Invalid(
                "files must be text and at most 256000 bytes each".into(),
            ));
        }
        total += file.content.len();
    }
    if total > MAX_TOTAL_BYTES {
        return Err(ToolError::Invalid(
            "total file content must be at most 500000 bytes".into(),
        ));
    }
    Ok(())
}
