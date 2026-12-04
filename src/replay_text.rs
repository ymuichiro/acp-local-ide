//! Bounded comparisons of role-ordered text and reported tool-call fields.
//! These projections do not reconcile or merge complete histories.

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_SEGMENTS: usize = 8192;
const MAX_TOOL_CALLS: usize = 512;
const MAX_TOOL_ID_BYTES: usize = 512;
const MAX_ORDER_ITEMS: usize = MAX_SEGMENTS + MAX_TOOL_CALLS;
const MAX_IMAGE_BLOCKS: usize = 128;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONTENT_ORDER_ITEMS: usize = MAX_SEGMENTS + MAX_IMAGE_BLOCKS;
const MAX_RESOURCE_LINKS: usize = 128;
const MAX_RESOURCE_ORDER_ITEMS: usize = MAX_CONTENT_ORDER_ITEMS + MAX_RESOURCE_LINKS;
const MAX_RESOURCE_LINK_BYTES: usize = 512 * 1024;
const MAX_RESOURCE_URI_BYTES: usize = 8192;
const MAX_RESOURCE_NAME_BYTES: usize = 4096;
const TOOL_FIELDS: [&str; 8] = [
    "title",
    "name",
    "kind",
    "status",
    "locations",
    "content",
    "rawInput",
    "rawOutput",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    User,
    Agent,
}

/// Compares only top-level user/agent message image bytes represented by
/// validated local IDs and canonical inline ACP image data. It does not read
/// the local media file or compare annotations, URIs, or tool output images.
#[derive(Default)]
struct ImageStream {
    blocks: Vec<(Role, String, String)>,
    bytes: usize,
    invalid: bool,
}

impl ImageStream {
    fn record(&mut self, role: Role, mime: &str, id: &str, size: Option<usize>) {
        if self.invalid {
            return;
        }
        let extension = match mime {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            _ => {
                self.invalid = true;
                return;
            }
        };
        let valid_id = id
            .strip_suffix(&format!(".{extension}"))
            .is_some_and(|hash| {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            });
        let total = size.and_then(|size| self.bytes.checked_add(size));
        if !valid_id
            || self.blocks.len() >= MAX_IMAGE_BLOCKS
            || size.is_some_and(|size| size == 0 || size > crate::media::MAX_IMAGE_BYTES)
            || (size.is_some() && total.is_none_or(|bytes| bytes > MAX_IMAGE_BYTES))
        {
            self.invalid = true;
            return;
        }
        if let Some(total) = total {
            self.bytes = total;
        }
        self.blocks.push((role, mime.to_owned(), id.to_owned()));
    }

    fn local(&mut self, role: Role, value: &Value) {
        let Some(object) = value.as_object() else {
            self.invalid = true;
            return;
        };
        let (Some(mime), Some(id)) = (
            object.get("mimeType").and_then(Value::as_str),
            object.get("assetId").and_then(Value::as_str),
        ) else {
            self.invalid = true;
            return;
        };
        if object.contains_key("data") {
            self.invalid = true;
            return;
        }
        let size = match object.get("size") {
            Some(value) => match value.as_u64().and_then(|value| usize::try_from(value).ok()) {
                Some(size) => Some(size),
                None => {
                    self.invalid = true;
                    return;
                }
            },
            None => None,
        };
        self.record(role, mime, id, size);
    }

    fn replay(&mut self, role: Role, value: &Value) {
        if self.invalid {
            return;
        }
        let (Some(mime), Some(data)) = (
            value.get("mimeType").and_then(Value::as_str),
            value.get("data").and_then(Value::as_str),
        ) else {
            self.invalid = true;
            return;
        };
        if self.blocks.len() >= MAX_IMAGE_BLOCKS
            || data.len() > crate::media::MAX_IMAGE_BYTES.div_ceil(3) * 4
        {
            self.invalid = true;
            return;
        }
        let input = crate::media::ImageInput {
            mime_type: mime.into(),
            data: data.into(),
        };
        let Ok(images) = crate::media::validate_images(&[input]) else {
            self.invalid = true;
            return;
        };
        let info = images[0].info();
        self.record(role, info.mime_type, &info.asset_id, Some(info.size));
    }

    fn content(&mut self, role: Role, content: Option<&Value>, replay: bool) {
        let Some(value) = content.filter(|value| value.is_object()) else {
            self.invalid = true;
            return;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("image") if replay => self.replay(role, value),
            Some("image") => self.local(role, value),
            Some(_) => {}
            None => self.invalid = true,
        }
    }
}

/// Preserve text around validated top-level images and, when requested, resource
/// link hashes. The values never enter the report. Message boundaries and
/// unsupported content are not reconstructed.
#[derive(Debug, PartialEq, Eq)]
enum ContentOrderItem {
    Text(Role, String),
    Image(Role, String, String),
    ResourceLink(Role, String, String),
}

#[derive(Default)]
struct ContentOrderStream<const MAX_ITEMS: usize = MAX_CONTENT_ORDER_ITEMS> {
    items: Vec<ContentOrderItem>,
    text_bytes: usize,
    invalid: bool,
    other_content: bool,
}

impl<const MAX_ITEMS: usize> ContentOrderStream<MAX_ITEMS> {
    fn text(&mut self, role: Role, text: &str) {
        if self.invalid || text.is_empty() {
            return;
        }
        let Some(total) = self.text_bytes.checked_add(text.len()) else {
            self.invalid = true;
            return;
        };
        if total > MAX_TEXT_BYTES {
            self.invalid = true;
            return;
        }
        if let Some(ContentOrderItem::Text(last_role, previous)) = self.items.last_mut()
            && *last_role == role
        {
            previous.push_str(text);
        } else {
            if self.items.len() >= MAX_ITEMS {
                self.invalid = true;
                return;
            }
            self.items
                .push(ContentOrderItem::Text(role, text.to_owned()));
        }
        self.text_bytes = total;
    }

    fn image(&mut self, images: &ImageStream) {
        if self.invalid {
            return;
        }
        if images.invalid || self.items.len() >= MAX_ITEMS {
            self.invalid = true;
            return;
        }
        let Some((role, mime, id)) = images.blocks.last() else {
            self.invalid = true;
            return;
        };
        self.items
            .push(ContentOrderItem::Image(*role, mime.clone(), id.clone()));
    }

    fn links(&mut self, links: &ResourceLinkStream, start: usize) {
        if self.invalid {
            return;
        }
        if links.invalid || start > links.blocks.len() {
            self.invalid = true;
            return;
        }
        for (role, uri, name) in &links.blocks[start..] {
            if self.items.len() >= MAX_ITEMS {
                self.invalid = true;
                return;
            }
            self.items.push(ContentOrderItem::ResourceLink(
                *role,
                uri.clone(),
                name.clone(),
            ));
        }
    }

    fn content_with_links(
        &mut self,
        role: Role,
        content: Option<&Value>,
        images: &ImageStream,
        links: &ResourceLinkStream,
        previous_links: usize,
    ) {
        if content
            .and_then(|value| value.get("type"))
            .and_then(Value::as_str)
            == Some("resource_link")
        {
            self.links(links, previous_links);
        } else {
            self.content(role, content, images);
        }
    }

    fn content(&mut self, role: Role, content: Option<&Value>, images: &ImageStream) {
        let Some(content) = content.and_then(Value::as_object) else {
            self.invalid = true;
            return;
        };
        match content.get("type").and_then(Value::as_str) {
            Some("text") => match content.get("text").and_then(Value::as_str) {
                Some(text) => self.text(role, text),
                None => self.invalid = true,
            },
            Some("image") => self.image(images),
            Some(_) => self.other_content = true,
            None => self.invalid = true,
        }
    }
}

/// Compare only the exact URI and name strings of top-level resource links.
/// A locally recorded user prompt stores hashes, not the absolute URI. A
/// legacy prompt with references and no hashes cannot be reconstructed from
/// the current workspace path, which may have changed since submission.
#[derive(Default)]
struct ResourceLinkStream {
    blocks: Vec<(Role, String, String)>,
    bytes: usize,
    invalid: bool,
}

impl ResourceLinkStream {
    fn record_hashes(&mut self, role: Role, uri_hash: &str, name_hash: &str) {
        let valid = |hash: &str| {
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        if self.invalid {
            return;
        }
        if self.blocks.len() >= MAX_RESOURCE_LINKS || !valid(uri_hash) || !valid(name_hash) {
            self.invalid = true;
            return;
        }
        self.blocks
            .push((role, uri_hash.to_owned(), name_hash.to_owned()));
    }

    fn recorded_user(&mut self, references: Option<&Value>, digests: Option<&Value>) {
        let references = match references {
            Some(Value::Array(items)) => items.len(),
            None => 0,
            _ => {
                self.invalid = true;
                return;
            }
        };
        let digests = match digests {
            Some(Value::Array(items)) => items.as_slice(),
            None if references == 0 => &[],
            _ => {
                self.invalid = true;
                return;
            }
        };
        if references != digests.len()
            || references > MAX_RESOURCE_LINKS.saturating_sub(self.blocks.len())
        {
            self.invalid = true;
            return;
        }
        for digest in digests {
            match (
                digest.get("uriSha256").and_then(Value::as_str),
                digest.get("nameSha256").and_then(Value::as_str),
            ) {
                (Some(uri), Some(name)) => self.record_hashes(Role::User, uri, name),
                _ => self.invalid = true,
            }
        }
    }

    fn content(&mut self, role: Role, content: Option<&Value>) {
        if self.invalid {
            return;
        }
        let Some(content) = content.and_then(Value::as_object) else {
            self.invalid = true;
            return;
        };
        match content.get("type").and_then(Value::as_str) {
            Some("resource_link") => {}
            Some(_) => return,
            None => {
                self.invalid = true;
                return;
            }
        }
        let (Some(uri), Some(name)) = (
            content.get("uri").and_then(Value::as_str),
            content.get("name").and_then(Value::as_str),
        ) else {
            self.invalid = true;
            return;
        };
        let total = self
            .bytes
            .checked_add(uri.len())
            .and_then(|v| v.checked_add(name.len()));
        if uri.is_empty()
            || name.is_empty()
            || uri.len() > MAX_RESOURCE_URI_BYTES
            || name.len() > MAX_RESOURCE_NAME_BYTES
            || total.is_none_or(|v| v > MAX_RESOURCE_LINK_BYTES)
        {
            self.invalid = true;
            return;
        }
        self.bytes = total.unwrap();
        self.record_hashes(
            role,
            &format!("{:x}", Sha256::digest(uri.as_bytes())),
            &format!("{:x}", Sha256::digest(name.as_bytes())),
        );
    }
}

#[derive(Default)]
struct TextStream {
    segments: Vec<(Role, String)>,
    bytes: usize,
    other_content: bool,
    invalid: bool,
}

impl TextStream {
    fn add(&mut self, role: Role, text: &str) {
        if self.invalid || text.is_empty() {
            return;
        }
        let Some(size) = self.bytes.checked_add(text.len()) else {
            self.invalid = true;
            return;
        };
        if size > MAX_TEXT_BYTES {
            self.invalid = true;
            return;
        }
        if let Some((last_role, value)) = self.segments.last_mut()
            && *last_role == role
        {
            value.push_str(text);
        } else {
            if self.segments.len() >= MAX_SEGMENTS {
                self.invalid = true;
                return;
            }
            self.segments.push((role, text.to_owned()));
        }
        self.bytes = size;
    }

    fn content(&mut self, role: Role, content: Option<&Value>) {
        let Some(content) = content.and_then(Value::as_object) else {
            self.invalid = true;
            return;
        };
        match content.get("type").and_then(Value::as_str) {
            Some("text") => match content.get("text").and_then(Value::as_str) {
                Some(text) => self.add(role, text),
                None => self.invalid = true,
            },
            Some(_) => self.other_content = true,
            None => self.invalid = true,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum OrderItem {
    Text(Role),
    Tool(String),
}

/// A deliberately limited sequence: adjacent chunks of the same role are
/// combined, and only the initial notification for each tool is included.
/// IDs and contents remain internal and are never returned in the report.
#[derive(Default)]
struct OrderStream {
    items: Vec<OrderItem>,
    invalid: bool,
    other_content: bool,
}

impl OrderStream {
    fn push(&mut self, item: OrderItem) {
        if self.invalid {
            return;
        }
        if matches!((&item, self.items.last()), (OrderItem::Text(a), Some(OrderItem::Text(b))) if a == b)
        {
            return;
        }
        if self.items.len() >= MAX_ORDER_ITEMS {
            self.invalid = true;
            return;
        }
        self.items.push(item);
    }

    fn text(&mut self, role: Role, text: &str) {
        if !text.is_empty() {
            self.push(OrderItem::Text(role));
        }
    }

    fn content(&mut self, role: Role, content: Option<&Value>) {
        let Some(content) = content.and_then(Value::as_object) else {
            self.invalid = true;
            return;
        };
        match content.get("type").and_then(Value::as_str) {
            Some("text") => match content.get("text").and_then(Value::as_str) {
                Some(text) => self.text(role, text),
                None => self.invalid = true,
            },
            Some(_) => self.other_content = true,
            None => self.invalid = true,
        }
    }

    fn tool(&mut self, update: &Value) {
        match update.get("toolCallId").and_then(Value::as_str) {
            Some(id) if !id.is_empty() && id.len() <= MAX_TOOL_ID_BYTES => {
                self.push(OrderItem::Tool(id.to_owned()));
            }
            _ => self.invalid = true,
        }
    }
}

/// Fold only the documented final values of tool notifications. The agent's
/// ID and content never leave this comparison as part of its report.
#[derive(Default)]
struct ToolStream {
    calls: BTreeMap<String, BTreeMap<&'static str, Value>>,
    order: Vec<String>,
    invalid: bool,
    other_fields: bool,
}

impl ToolStream {
    fn update(&mut self, update: &Value) {
        let kind = update.get("sessionUpdate").and_then(Value::as_str);
        if !matches!(kind, Some("tool_call" | "tool_call_update")) || self.invalid {
            return;
        }
        let Some(fields) = update.as_object() else {
            self.invalid = true;
            return;
        };
        let Some(id) = fields
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= MAX_TOOL_ID_BYTES)
        else {
            self.invalid = true;
            return;
        };
        if kind == Some("tool_call") {
            if self.calls.contains_key(id)
                || self.calls.len() >= MAX_TOOL_CALLS
                || !fields.get("title").is_some_and(Value::is_string)
            {
                self.invalid = true;
                return;
            }
            self.order.push(id.to_owned());
            let defaults = BTreeMap::from([
                ("kind", Value::String("other".to_owned())),
                ("status", Value::String("pending".to_owned())),
            ]);
            self.calls.insert(id.to_owned(), defaults);
        }
        let Some(current) = self.calls.get_mut(id) else {
            // A patch without its initial call cannot describe a full result.
            self.invalid = true;
            return;
        };
        self.other_fields |= fields.keys().any(|key| {
            key != "sessionUpdate" && key != "toolCallId" && !TOOL_FIELDS.contains(&key.as_str())
        });
        for field in TOOL_FIELDS {
            let Some(value) = fields.get(field).filter(|value| !value.is_null()) else {
                continue;
            };
            let valid = match field {
                "title" | "name" | "kind" | "status" => value.is_string(),
                "locations" | "content" => value.is_array(),
                "rawInput" | "rawOutput" => true,
                _ => unreachable!(),
            };
            if !valid {
                self.invalid = true;
                return;
            }
            current.insert(field, value.clone());
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolComparison {
    pub status: &'static str,
    pub local_calls: usize,
    pub agent_calls: usize,
    pub same_call_order: bool,
    pub different_fields: Vec<&'static str>,
    pub missing_fields: Vec<&'static str>,
    pub other_fields_uncompared: bool,
}

fn compare_tools(local: ToolStream, agent: ToolStream, unavailable: bool) -> ToolComparison {
    let same_call_order = local.order == agent.order;
    let mut different = BTreeSet::new();
    let mut missing = BTreeSet::new();
    for (id, local_fields) in &local.calls {
        let Some(agent_fields) = agent.calls.get(id) else {
            continue;
        };
        for field in TOOL_FIELDS {
            match (local_fields.get(field), agent_fields.get(field)) {
                (Some(Value::Object(left)), Some(Value::Object(right)))
                    if matches!(field, "rawInput" | "rawOutput") =>
                {
                    // Opaque payloads may omit fields during replay. Compare
                    // shared top-level values without claiming missing keys
                    // differed or recursively normalizing their contents.
                    for (key, value) in left {
                        match right.get(key) {
                            Some(other) if other != value => {
                                different.insert(field);
                            }
                            None => {
                                missing.insert(field);
                            }
                            _ => {}
                        }
                    }
                    if right.keys().any(|key| !left.contains_key(key)) {
                        missing.insert(field);
                    }
                }
                (Some(left), Some(right)) if left != right => {
                    different.insert(field);
                }
                (Some(_), None) | (None, Some(_)) => {
                    missing.insert(field);
                }
                _ => {}
            }
        }
    }
    let status = if unavailable || local.invalid || agent.invalid {
        "unavailable"
    } else if local.calls.is_empty() && agent.calls.is_empty() {
        "none"
    } else if !same_call_order || !different.is_empty() {
        "different"
    } else if !missing.is_empty() {
        "partial"
    } else {
        "matches"
    };
    ToolComparison {
        status,
        local_calls: local.calls.len(),
        agent_calls: agent.calls.len(),
        same_call_order,
        different_fields: different.into_iter().collect(),
        missing_fields: missing.into_iter().collect(),
        other_fields_uncompared: local.other_fields || agent.other_fields,
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TextComparison {
    /// Match applies only to ordered role/text, not messages or complete history.
    pub status: &'static str,
    pub local_segments: usize,
    pub agent_segments: usize,
    pub other_content_uncompared: bool,
    pub tool_calls: ToolComparison,
    pub relative_order: RelativeOrderComparison,
    pub image_blocks: ImageComparison,
    pub content_order: ContentOrderComparison,
    pub resource_links: ResourceLinkComparison,
    pub resource_order: ContentOrderComparison,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResourceLinkComparison {
    pub status: &'static str,
    pub local_links: usize,
    pub agent_links: usize,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContentOrderComparison {
    pub status: &'static str,
    pub local_items: usize,
    pub agent_items: usize,
    pub other_content_uncompared: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImageComparison {
    pub status: &'static str,
    pub local_blocks: usize,
    pub agent_blocks: usize,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RelativeOrderComparison {
    pub status: &'static str,
    pub local_items: usize,
    pub agent_items: usize,
    pub other_content_uncompared: bool,
}

#[derive(Default)]
pub(crate) struct TextComparator {
    local: TextStream,
    agent: TextStream,
    local_tools: ToolStream,
    agent_tools: ToolStream,
    local_order: OrderStream,
    agent_order: OrderStream,
    local_images: ImageStream,
    agent_images: ImageStream,
    local_content_order: ContentOrderStream,
    agent_content_order: ContentOrderStream,
    local_links: ResourceLinkStream,
    agent_links: ResourceLinkStream,
    local_resource_order: ContentOrderStream<MAX_RESOURCE_ORDER_ITEMS>,
    agent_resource_order: ContentOrderStream<MAX_RESOURCE_ORDER_ITEMS>,
    unavailable: bool,
}

impl TextComparator {
    pub(crate) fn unavailable(&mut self) {
        self.unavailable = true;
    }

    pub(crate) fn local_event(&mut self, event: &Value) {
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            self.unavailable = true;
            return;
        };
        let data = event.get("data").unwrap_or(&Value::Null);
        match kind {
            "user" => {
                let Some(text) = data.get("text").and_then(Value::as_str) else {
                    self.unavailable = true;
                    return;
                };
                // Rust prompts are recorded and sent as text, references,
                // then images. The hashes do not prove successful delivery.
                self.local_content_order.text(Role::User, text);
                self.local_resource_order.text(Role::User, text);
                let previous_links = self.local_links.blocks.len();
                self.local_links
                    .recorded_user(data.get("references"), data.get("resourceLinkDigests"));
                self.local_resource_order
                    .links(&self.local_links, previous_links);
                for key in ["images", "references"] {
                    if let Some(value) = data.get(key) {
                        match value.as_array() {
                            Some(values) if !values.is_empty() => {
                                self.local.other_content = true;
                                self.local_order.other_content = true;
                                if key == "images" {
                                    for image in values {
                                        self.local_images.local(Role::User, image);
                                        self.local_content_order.image(&self.local_images);
                                        self.local_resource_order.image(&self.local_images);
                                    }
                                } else {
                                    self.local_content_order.other_content = true;
                                }
                            }
                            Some(_) => {}
                            None => self.unavailable = true,
                        }
                    }
                }
                self.local.add(Role::User, text);
                self.local_order.text(Role::User, text);
            }
            "update" => {
                let replay = event.get("replay").and_then(Value::as_bool) == Some(true);
                self.local_tools.update(data);
                match data.get("sessionUpdate").and_then(Value::as_str) {
                    Some("user_message_chunk") if replay => {
                        self.local.content(Role::User, data.get("content"));
                        self.local_order.content(Role::User, data.get("content"));
                        self.local_images
                            .content(Role::User, data.get("content"), false);
                        self.local_content_order.content(
                            Role::User,
                            data.get("content"),
                            &self.local_images,
                        );
                        let previous_links = self.local_links.blocks.len();
                        self.local_links.content(Role::User, data.get("content"));
                        self.local_resource_order.content_with_links(
                            Role::User,
                            data.get("content"),
                            &self.local_images,
                            &self.local_links,
                            previous_links,
                        );
                    }
                    Some("user_message_chunk") => {} // live echo of the recorded prompt
                    Some("agent_message_chunk") => {
                        self.local.content(Role::Agent, data.get("content"));
                        self.local_order.content(Role::Agent, data.get("content"));
                        self.local_images
                            .content(Role::Agent, data.get("content"), false);
                        self.local_content_order.content(
                            Role::Agent,
                            data.get("content"),
                            &self.local_images,
                        );
                        let previous_links = self.local_links.blocks.len();
                        self.local_links.content(Role::Agent, data.get("content"));
                        self.local_resource_order.content_with_links(
                            Role::Agent,
                            data.get("content"),
                            &self.local_images,
                            &self.local_links,
                            previous_links,
                        );
                    }
                    Some("tool_call") => {
                        self.local.other_content = true;
                        self.local_order.tool(data);
                        self.local_content_order.other_content = true;
                        self.local_resource_order.other_content = true;
                    }
                    Some("tool_call_update") => {
                        self.local.other_content = true;
                        self.local_content_order.other_content = true;
                        self.local_resource_order.other_content = true;
                    }
                    Some(
                        "available_commands_update"
                        | "config_option_update"
                        | "usage_update"
                        | "session_info_update",
                    ) => {}
                    Some(_) => {
                        self.local.other_content = true;
                        self.local_order.other_content = true;
                        self.local_content_order.other_content = true;
                        self.local_resource_order.other_content = true;
                    }
                    None => self.unavailable = true,
                }
            }
            "history_snapshot" => self.unavailable = true,
            "turn_workspace" | "turn_end" | "turn_error" | "cancel_requested"
            | "connection_closed" | "launch_policy" => {}
            _ => {
                self.local.other_content = true;
                self.local_order.other_content = true;
                self.local_content_order.other_content = true;
                self.local_resource_order.other_content = true;
            }
        }
    }

    pub(crate) fn agent_update(&mut self, params: &Value, expected_session: &str) {
        if params.get("sessionId").and_then(Value::as_str) != Some(expected_session) {
            self.unavailable = true;
            return;
        }
        let Some(update) = params.get("update").and_then(Value::as_object) else {
            self.unavailable = true;
            return;
        };
        self.agent_tools.update(&params["update"]);
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("user_message_chunk") => {
                self.agent.content(Role::User, update.get("content"));
                self.agent_order.content(Role::User, update.get("content"));
                self.agent_images
                    .content(Role::User, update.get("content"), true);
                self.agent_content_order.content(
                    Role::User,
                    update.get("content"),
                    &self.agent_images,
                );
                let previous_links = self.agent_links.blocks.len();
                self.agent_links.content(Role::User, update.get("content"));
                self.agent_resource_order.content_with_links(
                    Role::User,
                    update.get("content"),
                    &self.agent_images,
                    &self.agent_links,
                    previous_links,
                );
            }
            Some("agent_message_chunk") => {
                self.agent.content(Role::Agent, update.get("content"));
                self.agent_order.content(Role::Agent, update.get("content"));
                self.agent_images
                    .content(Role::Agent, update.get("content"), true);
                self.agent_content_order.content(
                    Role::Agent,
                    update.get("content"),
                    &self.agent_images,
                );
                let previous_links = self.agent_links.blocks.len();
                self.agent_links.content(Role::Agent, update.get("content"));
                self.agent_resource_order.content_with_links(
                    Role::Agent,
                    update.get("content"),
                    &self.agent_images,
                    &self.agent_links,
                    previous_links,
                );
            }
            Some("tool_call") => {
                self.agent.other_content = true;
                self.agent_order.tool(&params["update"]);
                self.agent_content_order.other_content = true;
                self.agent_resource_order.other_content = true;
            }
            Some("tool_call_update") => {
                self.agent.other_content = true;
                self.agent_content_order.other_content = true;
                self.agent_resource_order.other_content = true;
            }
            Some(
                "available_commands_update"
                | "config_option_update"
                | "usage_update"
                | "session_info_update",
            ) => {}
            Some(_) => {
                self.agent.other_content = true;
                self.agent_order.other_content = true;
                self.agent_content_order.other_content = true;
                self.agent_resource_order.other_content = true;
            }
            None => self.unavailable = true,
        }
    }

    pub(crate) fn finish(self) -> TextComparison {
        let status = if self.unavailable
            || self.local.invalid
            || self.agent.invalid
            || self.local.segments.is_empty()
            || self.agent.segments.is_empty()
        {
            "unavailable"
        } else if self.local.segments == self.agent.segments {
            "matches"
        } else {
            "different"
        };
        let local_items = self.local_order.items.len();
        let agent_items = self.agent_order.items.len();
        let order_other_content = self.local_order.other_content || self.agent_order.other_content;
        let relative_order_status = if self.unavailable
            || self.local.invalid
            || self.agent.invalid
            || self.local_tools.invalid
            || self.agent_tools.invalid
            || self.local_order.invalid
            || self.agent_order.invalid
            || self.local.segments.is_empty()
            || self.agent.segments.is_empty()
        {
            "unavailable"
        } else if self.local_tools.calls.is_empty() && self.agent_tools.calls.is_empty() {
            "none"
        } else if self.local_order.items != self.agent_order.items {
            "different"
        } else if order_other_content {
            "partial"
        } else {
            "matches"
        };
        let image_status =
            if self.unavailable || self.local_images.invalid || self.agent_images.invalid {
                "unavailable"
            } else if self.local_images.blocks.is_empty() && self.agent_images.blocks.is_empty() {
                "none"
            } else if self.local_images.blocks == self.agent_images.blocks {
                "matches"
            } else {
                "different"
            };
        let content_local_items = self.local_content_order.items.len();
        let content_agent_items = self.agent_content_order.items.len();
        let content_other =
            self.local_content_order.other_content || self.agent_content_order.other_content;
        let content_has_text = self
            .local_content_order
            .items
            .iter()
            .chain(&self.agent_content_order.items)
            .any(|item| matches!(item, ContentOrderItem::Text(..)));
        let content_has_image = self
            .local_content_order
            .items
            .iter()
            .chain(&self.agent_content_order.items)
            .any(|item| matches!(item, ContentOrderItem::Image(..)));
        let content_status = if self.unavailable
            || self.local.invalid
            || self.agent.invalid
            || self.local_content_order.invalid
            || self.agent_content_order.invalid
            || self.local_images.invalid
            || self.agent_images.invalid
        {
            "unavailable"
        } else if !content_has_text || !content_has_image {
            "none"
        } else if self.local_content_order.items != self.agent_content_order.items {
            "different"
        } else if content_other {
            "partial"
        } else {
            "matches"
        };
        let resource_status =
            if self.unavailable || self.local_links.invalid || self.agent_links.invalid {
                "unavailable"
            } else if self.local_links.blocks.is_empty() && self.agent_links.blocks.is_empty() {
                "none"
            } else if self.local_links.blocks == self.agent_links.blocks {
                "matches"
            } else {
                "different"
            };
        let resource_order_other =
            self.local_resource_order.other_content || self.agent_resource_order.other_content;
        let mut resource_items = self
            .local_resource_order
            .items
            .iter()
            .chain(&self.agent_resource_order.items);
        let has_link = resource_items
            .clone()
            .any(|item| matches!(item, ContentOrderItem::ResourceLink(..)));
        let has_other = resource_items.any(|item| {
            matches!(
                item,
                ContentOrderItem::Text(..) | ContentOrderItem::Image(..)
            )
        });
        let resource_order_status = if self.unavailable
            || self.local.invalid
            || self.agent.invalid
            || self.local_images.invalid
            || self.agent_images.invalid
            || self.local_links.invalid
            || self.agent_links.invalid
            || self.local_resource_order.invalid
            || self.agent_resource_order.invalid
        {
            "unavailable"
        } else if !has_link || !has_other {
            "none"
        } else if self.local_resource_order.items != self.agent_resource_order.items {
            "different"
        } else if resource_order_other {
            "partial"
        } else {
            "matches"
        };
        TextComparison {
            status,
            local_segments: self.local.segments.len(),
            agent_segments: self.agent.segments.len(),
            other_content_uncompared: self.local.other_content || self.agent.other_content,
            tool_calls: compare_tools(self.local_tools, self.agent_tools, self.unavailable),
            relative_order: RelativeOrderComparison {
                status: relative_order_status,
                local_items,
                agent_items,
                other_content_uncompared: order_other_content,
            },
            image_blocks: ImageComparison {
                status: image_status,
                local_blocks: self.local_images.blocks.len(),
                agent_blocks: self.agent_images.blocks.len(),
            },
            content_order: ContentOrderComparison {
                status: content_status,
                local_items: content_local_items,
                agent_items: content_agent_items,
                other_content_uncompared: content_other,
            },
            resource_links: ResourceLinkComparison {
                status: resource_status,
                local_links: self.local_links.blocks.len(),
                agent_links: self.agent_links.blocks.len(),
            },
            resource_order: ContentOrderComparison {
                status: resource_order_status,
                local_items: self.local_resource_order.items.len(),
                agent_items: self.agent_resource_order.items.len(),
                other_content_uncompared: resource_order_other,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::json;

    fn local(kind: &str, text: &str) -> Value {
        if kind == "user" {
            json!({"type":"user","data":{"text":text,"images":[],"references":[]}})
        } else {
            json!({"type":"update","data":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}})
        }
    }
    fn update(kind: &str, text: &str) -> Value {
        json!({"sessionId":"s","update":{"sessionUpdate":kind,"content":{"type":"text","text":text}}})
    }

    #[test]
    fn compares_exact_role_text_across_different_chunk_boundaries() {
        let mut comparison = TextComparator::default();
        comparison.local_event(&local("user", "hello"));
        comparison.local_event(&json!({"type":"update","data":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hello"}}}));
        comparison.local_event(&local("agent", "日本"));
        comparison.local_event(&local("agent", "語"));
        comparison.agent_update(&update("user_message_chunk", "hel"), "s");
        comparison.agent_update(&update("user_message_chunk", "lo"), "s");
        comparison.agent_update(&update("agent_message_chunk", "日本語"), "s");
        let result = comparison.finish();
        assert_eq!(result.status, "matches");
        assert_eq!((result.local_segments, result.agent_segments), (2, 2));
        assert!(!result.other_content_uncompared);
    }

    #[test]
    fn distinguishes_differences_unavailable_sources_and_uncompared_data() {
        let mut different = TextComparator::default();
        different.local_event(&local("user", "a"));
        different.agent_update(&update("user_message_chunk", "b"), "s");
        different.local_event(&json!({"type":"update","data":{"sessionUpdate":"tool_call"}}));
        let result = different.finish();
        assert_eq!(result.status, "different");
        assert!(result.other_content_uncompared);

        let mut incomplete = TextComparator::default();
        incomplete.local_event(&local("user", "a"));
        incomplete.agent_update(&update("user_message_chunk", "a"), "other");
        assert_eq!(incomplete.finish().status, "unavailable");

        let mut legacy = TextComparator::default();
        legacy.local_event(&json!({"type":"history_snapshot","data":{}}));
        legacy.agent_update(&update("user_message_chunk", "a"), "s");
        assert_eq!(legacy.finish().status, "unavailable");
    }

    #[test]
    fn relative_order_detects_tool_position_even_when_text_and_tool_values_match() {
        let call = json!({"sessionUpdate":"tool_call","toolCallId":"private-id","title":"test"});
        let mut comparison = TextComparator::default();
        comparison.local_event(&local("user", "question"));
        comparison.local_event(&local("agent", "before"));
        comparison.local_event(&json!({"type":"update","data":call}));
        comparison.local_event(&local("agent", "after"));
        comparison.agent_update(&update("user_message_chunk", "question"), "s");
        comparison.agent_update(&update("agent_message_chunk", "beforeafter"), "s");
        comparison.agent_update(&json!({"sessionId":"s","update":call}), "s");
        let result = comparison.finish();
        assert_eq!(result.status, "matches");
        assert_eq!(result.tool_calls.status, "matches");
        assert_eq!(result.relative_order.status, "different");
        assert!(
            !serde_json::to_string(&result.relative_order)
                .unwrap()
                .contains("private-id")
        );
    }

    #[test]
    fn relative_order_combines_text_chunks_and_marks_uncompared_content() {
        let call = json!({"sessionUpdate":"tool_call","toolCallId":"a","title":"test"});
        let build = |image: bool| {
            let mut comparison = TextComparator::default();
            comparison.local_event(&local("user", "hello"));
            comparison.local_event(&local("agent", "be"));
            comparison.local_event(&local("agent", "fore"));
            comparison.local_event(&json!({"type":"update","data":call}));
            comparison.local_event(&local("agent", "after"));
            comparison.agent_update(&update("user_message_chunk", "hel"), "s");
            comparison.agent_update(&update("user_message_chunk", "lo"), "s");
            comparison.agent_update(&update("agent_message_chunk", "before"), "s");
            comparison.agent_update(&json!({"sessionId":"s","update":call}), "s");
            comparison.agent_update(&update("agent_message_chunk", "af"), "s");
            if image {
                comparison.agent_update(&json!({"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"image"}}}), "s");
            }
            comparison.agent_update(&update("agent_message_chunk", "ter"), "s");
            comparison.finish()
        };
        let result = build(false);
        assert_eq!(result.relative_order.status, "matches");
        assert_eq!(
            (
                result.relative_order.local_items,
                result.relative_order.agent_items
            ),
            (4, 4)
        );
        let result = build(true);
        assert_eq!(result.relative_order.status, "partial");
        assert!(result.relative_order.other_content_uncompared);
        assert_eq!(result.status, "matches");
    }

    #[test]
    fn relative_order_never_matches_invalid_or_unavailable_sources() {
        let mut invalid = TextComparator::default();
        invalid.local_event(&local("user", "hello"));
        invalid.agent_update(&update("user_message_chunk", "hello"), "s");
        invalid.local_event(
            &json!({"type":"update","data":{"sessionUpdate":"tool_call","title":"missing id"}}),
        );
        assert_eq!(invalid.finish().relative_order.status, "unavailable");
        let mut no_tools = TextComparator::default();
        no_tools.local_event(&local("user", "hello"));
        no_tools.agent_update(&update("user_message_chunk", "hello"), "s");
        assert_eq!(no_tools.finish().relative_order.status, "none");
    }

    #[test]
    fn oversized_or_malformed_text_is_never_reported_as_matching() {
        let mut comparison = TextComparator::default();
        comparison.local_event(&local("user", &"x".repeat(MAX_TEXT_BYTES + 1)));
        comparison.agent_update(&update("user_message_chunk", "x"), "s");
        assert_eq!(comparison.finish().status, "unavailable");
        let mut comparison = TextComparator::default();
        comparison.local_event(&json!({"type":"user","data":{"text":17}}));
        comparison.agent_update(&update("user_message_chunk", "x"), "s");
        assert_eq!(comparison.finish().status, "unavailable");
    }

    #[test]
    fn image_comparison_checks_content_identity_role_and_order_without_returning_data() {
        let first = b"\x89PNG\r\n\x1a\nfirst";
        let second = b"\x89PNG\r\n\x1a\nsecond";
        let local = |bytes: &[u8]| {
            let images = crate::media::validate_images(&[crate::media::ImageInput {
                mime_type: "image/png".into(),
                data: STANDARD.encode(bytes),
            }])
            .unwrap();
            serde_json::to_value(images[0].info()).unwrap()
        };
        let replay = |bytes: &[u8], role: &str| {
            json!({"sessionId":"s","update":{
            "sessionUpdate":role,"content":{"type":"image","mimeType":"image/png","data":STANDARD.encode(bytes)}}})
        };
        let mut matched = TextComparator::default();
        matched.local_event(
            &json!({"type":"user","data":{"text":"","images":[local(first),local(second)]}}),
        );
        matched.agent_update(&replay(first, "user_message_chunk"), "s");
        matched.agent_update(&replay(second, "user_message_chunk"), "s");
        let result = matched.finish();
        assert_eq!(result.image_blocks.status, "matches");
        assert_eq!(
            (
                result.image_blocks.local_blocks,
                result.image_blocks.agent_blocks
            ),
            (2, 2)
        );
        let encoded = serde_json::to_string(&result.image_blocks).unwrap();
        assert!(!encoded.contains(&STANDARD.encode(first)));
        assert!(!encoded.contains(local(first)["assetId"].as_str().unwrap()));

        let mut reordered = TextComparator::default();
        reordered.local_event(
            &json!({"type":"user","data":{"text":"","images":[local(first),local(second)]}}),
        );
        reordered.agent_update(&replay(second, "user_message_chunk"), "s");
        reordered.agent_update(&replay(first, "user_message_chunk"), "s");
        assert_eq!(reordered.finish().image_blocks.status, "different");

        let mut wrong_role = TextComparator::default();
        wrong_role.local_event(&json!({"type":"user","data":{"text":"","images":[local(first)]}}));
        wrong_role.agent_update(&replay(first, "agent_message_chunk"), "s");
        assert_eq!(wrong_role.finish().image_blocks.status, "different");

        let mut agent_output = TextComparator::default();
        let mut image = local(first);
        image["type"] = json!("image");
        image.as_object_mut().unwrap().remove("size");
        agent_output.local_event(&json!({"type":"update","data":{"sessionUpdate":"agent_message_chunk","content":image}}));
        agent_output.agent_update(&replay(first, "agent_message_chunk"), "s");
        assert_eq!(agent_output.finish().image_blocks.status, "matches");
    }

    #[test]
    fn image_comparison_refuses_invalid_or_excessive_data() {
        let mut invalid = TextComparator::default();
        invalid.local_event(&json!({"type":"user","data":{"text":"a","images":[{"assetId":"not-a-hash.png","mimeType":"image/png"}]}}));
        invalid.agent_update(&update("user_message_chunk", "a"), "s");
        assert_eq!(invalid.finish().image_blocks.status, "unavailable");

        let mut invalid_replay = TextComparator::default();
        invalid_replay.agent_update(
            &json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"image","mimeType":"image/png","data":"not-base64"}}}),
            "s",
        );
        assert_eq!(invalid_replay.finish().image_blocks.status, "unavailable");

        let mut wrong_session = TextComparator::default();
        wrong_session.agent_update(&update("user_message_chunk", "a"), "other");
        assert_eq!(wrong_session.finish().image_blocks.status, "unavailable");

        let mut excessive = TextComparator::default();
        let item =
            json!({"assetId":format!("{}.png", "a".repeat(64)),"mimeType":"image/png","size":1});
        excessive.local_event(
            &json!({"type":"user","data":{"text":"","images":vec![item; MAX_IMAGE_BLOCKS + 1]}}),
        );
        let result = excessive.finish().image_blocks;
        assert_eq!(result.status, "unavailable");
        assert_eq!(result.local_blocks, MAX_IMAGE_BLOCKS);

        let mut oversized = TextComparator::default();
        let item = json!({"assetId":format!("{}.png", "a".repeat(64)),"mimeType":"image/png","size":crate::media::MAX_IMAGE_BYTES});
        oversized.local_event(&json!({"type":"user","data":{"text":"","images":vec![item; 4]}}));
        assert_eq!(oversized.finish().image_blocks.status, "unavailable");
    }

    #[test]
    fn content_order_detects_an_image_within_otherwise_equal_text() {
        let bytes = b"\x89PNG\r\n\x1a\nsynthetic";
        let encoded = STANDARD.encode(bytes);
        let image = crate::media::validate_images(&[crate::media::ImageInput {
            mime_type: "image/png".into(),
            data: encoded.clone(),
        }])
        .unwrap()[0]
            .info();
        let event = json!({"type":"user","data":{"text":"abc","images":[image],"references":[]}});
        let image_update = json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"image","mimeType":"image/png","data":encoded}}});

        let mut same = TextComparator::default();
        same.local_event(&event);
        same.agent_update(&update("user_message_chunk", "a"), "s");
        same.agent_update(&update("user_message_chunk", "bc"), "s");
        same.agent_update(&image_update, "s");
        let result = same.finish();
        assert_eq!(result.status, "matches");
        assert_eq!(result.image_blocks.status, "matches");
        assert_eq!(result.content_order.status, "matches");
        assert_eq!(
            (
                result.content_order.local_items,
                result.content_order.agent_items
            ),
            (2, 2)
        );
        let report = serde_json::to_string(&result.content_order).unwrap();
        assert!(!report.contains("abc"));
        assert!(!report.contains(&encoded));
        assert!(!report.contains(&image.asset_id));

        let mut moved = TextComparator::default();
        moved.local_event(&event);
        moved.agent_update(&update("user_message_chunk", "a"), "s");
        moved.agent_update(&image_update, "s");
        moved.agent_update(&update("user_message_chunk", "bc"), "s");
        let result = moved.finish();
        assert_eq!(result.status, "matches");
        assert_eq!(result.image_blocks.status, "matches");
        assert_eq!(result.content_order.status, "different");
    }

    #[test]
    fn content_order_reports_projection_and_rejects_unavailable_inputs() {
        let bytes = b"\x89PNG\r\n\x1a\nsynthetic";
        let encoded = STANDARD.encode(bytes);
        let image = crate::media::validate_images(&[crate::media::ImageInput {
            mime_type: "image/png".into(),
            data: encoded.clone(),
        }])
        .unwrap()[0]
            .info();
        let image_update = json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"image","mimeType":"image/png","data":encoded}}});
        let mut projected = TextComparator::default();
        projected.local_event(&json!({"type":"user","data":{"text":"abc","images":[image],"references":[{"uri":"file:///synthetic"}]}}));
        projected.agent_update(&update("user_message_chunk", "abc"), "s");
        projected.agent_update(&image_update, "s");
        let result = projected.finish().content_order;
        assert_eq!(result.status, "partial");
        assert!(result.other_content_uncompared);

        let mut image_only = TextComparator::default();
        image_only.local_event(&json!({"type":"user","data":{"text":"","images":[image]}}));
        image_only.agent_update(&image_update, "s");
        assert_eq!(image_only.finish().content_order.status, "none");

        let mut unavailable = TextComparator::default();
        unavailable.local_event(&json!({"type":"user","data":{"text":"abc","images":[{"assetId":"bad","mimeType":"image/png"}]}}));
        unavailable.agent_update(&update("user_message_chunk", "abc"), "s");
        unavailable.agent_update(&image_update, "s");
        assert_eq!(unavailable.finish().content_order.status, "unavailable");
    }

    #[test]
    fn content_order_does_not_match_when_text_projection_exceeds_its_limit() {
        let bytes = b"\x89PNG\r\n\x1a\nsynthetic";
        let encoded = STANDARD.encode(bytes);
        let image = crate::media::validate_images(&[crate::media::ImageInput {
            mime_type: "image/png".into(),
            data: encoded.clone(),
        }])
        .unwrap()[0]
            .info();
        let mut comparison = TextComparator::default();
        for index in 0..=MAX_SEGMENTS {
            if index % 2 == 0 {
                comparison.local_event(&local("user", "x"));
                comparison.agent_update(&update("user_message_chunk", "x"), "s");
            } else {
                comparison.local_event(&local("agent", "x"));
                comparison.agent_update(&update("agent_message_chunk", "x"), "s");
            }
        }
        comparison.local_event(&json!({"type":"user","data":{"text":"","images":[image]}}));
        comparison.agent_update(
            &json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"image","mimeType":"image/png","data":encoded}}}),
            "s",
        );
        let result = comparison.finish();
        assert_eq!(result.status, "unavailable");
        assert_eq!(result.image_blocks.status, "matches");
        assert_eq!(result.content_order.status, "unavailable");
    }

    #[test]
    fn resource_links_compare_recorded_hashes_with_replayed_role_and_order() {
        let uri = "file:///synthetic%20workspace/%E6%97%A5%E6%9C%AC.txt";
        let name = "日本.txt";
        let digest = |value: &str| format!("{:x}", Sha256::digest(value.as_bytes()));
        let user = json!({"type":"user","data":{"text":"read", "references":[{"path":"日本.txt"}],
            "resourceLinkDigests":[{"uriSha256":digest(uri),"nameSha256":digest(name)}]}});
        let link = json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"resource_link","uri":uri,"name":name}}});
        let mut same = TextComparator::default();
        same.local_event(&user);
        same.agent_update(&link, "s");
        let result = same.finish().resource_links;
        assert_eq!(
            (result.status, result.local_links, result.agent_links),
            ("matches", 1, 1)
        );
        let report = serde_json::to_string(&result).unwrap();
        assert!(!report.contains(uri));
        assert!(!report.contains(name));
        assert!(!report.contains(&digest(uri)));

        let mut converted_to_text = TextComparator::default();
        converted_to_text.local_event(&user);
        converted_to_text.agent_update(&update("user_message_chunk", name), "s");
        assert_eq!(
            converted_to_text.finish().resource_links.status,
            "different"
        );

        let mut wrong_role = TextComparator::default();
        wrong_role.local_event(&user);
        let mut other = link.clone();
        other["update"]["sessionUpdate"] = json!("agent_message_chunk");
        wrong_role.agent_update(&other, "s");
        assert_eq!(wrong_role.finish().resource_links.status, "different");

        let mut changed = TextComparator::default();
        changed.local_event(&user);
        let mut other = link;
        other["update"]["content"]["uri"] = json!("file:///other.txt");
        changed.agent_update(&other, "s");
        assert_eq!(changed.finish().resource_links.status, "different");

        let second_uri = "file:///synthetic/second.txt";
        let second_name = "second.txt";
        let mut reordered = TextComparator::default();
        reordered.local_event(&json!({"type":"user","data":{"text":"read",
            "references":[{"path":"one"},{"path":"two"}], "resourceLinkDigests":[
                {"uriSha256":digest(uri),"nameSha256":digest(name)},
                {"uriSha256":digest(second_uri),"nameSha256":digest(second_name)}]}}));
        reordered.agent_update(
            &json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"resource_link","uri":second_uri,"name":second_name}}}),
            "s",
        );
        reordered.agent_update(
            &json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"resource_link","uri":uri,"name":name}}}),
            "s",
        );
        assert_eq!(reordered.finish().resource_links.status, "different");
    }

    #[test]
    fn resource_links_fail_closed_for_legacy_or_invalid_records_and_limits() {
        let mut legacy = TextComparator::default();
        legacy.local_event(&json!({"type":"user","data":{"text":"a","references":[{"path":"x"}]}}));
        legacy.agent_update(&update("user_message_chunk", "a"), "s");
        assert_eq!(legacy.finish().resource_links.status, "unavailable");

        let mut invalid = TextComparator::default();
        invalid.local_event(
            &json!({"type":"user","data":{"text":"a","references":[{"path":"x"}],
            "resourceLinkDigests":[{"uriSha256":"bad","nameSha256":"bad"}]}}),
        );
        assert_eq!(invalid.finish().resource_links.status, "unavailable");

        let mut mismatched_count = TextComparator::default();
        mismatched_count.local_event(
            &json!({"type":"user","data":{"text":"a","references":[{"path":"x"}],
            "resourceLinkDigests":[]}}),
        );
        assert_eq!(
            mismatched_count.finish().resource_links.status,
            "unavailable"
        );

        let mut excessive = TextComparator::default();
        excessive.agent_update(&json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"resource_link","uri":"x".repeat(MAX_RESOURCE_URI_BYTES + 1),"name":"x"}}}), "s");
        assert_eq!(excessive.finish().resource_links.status, "unavailable");

        let mut empty = TextComparator::default();
        empty.local_event(&local("user", "hello"));
        empty.agent_update(&update("user_message_chunk", "hello"), "s");
        assert_eq!(empty.finish().resource_links.status, "none");
    }

    #[test]
    fn resource_order_detects_movement_even_when_links_text_and_images_match() {
        let uri = "file:///synthetic/reference.txt";
        let name = "reference.txt";
        let digest = |value: &str| format!("{:x}", Sha256::digest(value.as_bytes()));
        let encoded = STANDARD.encode(b"\x89PNG\r\n\x1a\nsynthetic");
        let image = crate::media::validate_images(&[crate::media::ImageInput {
            mime_type: "image/png".into(),
            data: encoded.clone(),
        }])
        .unwrap()[0]
            .info();
        let local = json!({"type":"user","data":{"text":"abcd",
            "references":[{"path":name}], "images":[image],
            "resourceLinkDigests":[{"uriSha256":digest(uri),"nameSha256":digest(name)}]}});
        let link = json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"resource_link","uri":uri,"name":name}}});
        let image_update = json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"image","mimeType":"image/png","data":encoded}}});
        let mut same = TextComparator::default();
        same.local_event(&local);
        same.agent_update(&update("user_message_chunk", "ab"), "s");
        same.agent_update(&update("user_message_chunk", "cd"), "s");
        same.agent_update(&link, "s");
        same.agent_update(&image_update, "s");
        let result = same.finish();
        assert_eq!(result.resource_order.status, "matches");
        assert_eq!(
            (
                result.resource_order.local_items,
                result.resource_order.agent_items
            ),
            (3, 3)
        );
        let report = serde_json::to_string(&result).unwrap();
        for secret in ["abcd", uri, name, &digest(uri), &image.asset_id, &encoded] {
            assert!(!report.contains(secret));
        }

        let mut moved = TextComparator::default();
        moved.local_event(&local);
        moved.agent_update(&update("user_message_chunk", "ab"), "s");
        moved.agent_update(&link, "s");
        moved.agent_update(&update("user_message_chunk", "cd"), "s");
        moved.agent_update(&image_update, "s");
        let result = moved.finish();
        assert_eq!(result.status, "matches");
        assert_eq!(result.resource_links.status, "matches");
        assert_eq!(result.image_blocks.status, "matches");
        assert_eq!(result.resource_order.status, "different");

        let mut image_and_link = TextComparator::default();
        let mut no_text = local.clone();
        no_text["data"]["text"] = json!("");
        image_and_link.local_event(&no_text);
        image_and_link.agent_update(&link, "s");
        image_and_link.agent_update(&image_update, "s");
        let result = image_and_link.finish();
        assert_eq!(result.status, "unavailable");
        assert_eq!(result.resource_order.status, "matches");

        let mut swapped = TextComparator::default();
        swapped.local_event(&local);
        swapped.agent_update(&update("user_message_chunk", "abcd"), "s");
        swapped.agent_update(&image_update, "s");
        swapped.agent_update(&link, "s");
        let result = swapped.finish();
        assert_eq!(result.resource_links.status, "matches");
        assert_eq!(result.image_blocks.status, "matches");
        assert_eq!(result.resource_order.status, "different");
    }

    #[test]
    fn resource_order_marks_unsupported_and_unavailable_content() {
        let uri = "file:///synthetic/file";
        let name = "file";
        let digest = |value: &str| format!("{:x}", Sha256::digest(value.as_bytes()));
        let local = json!({"type":"user","data":{"text":"read",
            "references":[{"path":name}],
            "resourceLinkDigests":[{"uriSha256":digest(uri),"nameSha256":digest(name)}]}});
        let link = json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"resource_link","uri":uri,"name":name}}});
        let mut partial = TextComparator::default();
        partial.local_event(&local);
        partial.local_event(&json!({"type":"update","data":{"sessionUpdate":"unknown_update"}}));
        partial.agent_update(&update("user_message_chunk", "read"), "s");
        partial.agent_update(&link, "s");
        let result = partial.finish();
        assert_eq!(result.resource_order.status, "partial");
        assert!(result.resource_order.other_content_uncompared);

        let mut legacy = TextComparator::default();
        legacy.local_event(
            &json!({"type":"user","data":{"text":"read","references":[{"path":name}]}}),
        );
        legacy.agent_update(&update("user_message_chunk", "read"), "s");
        legacy.agent_update(&link, "s");
        assert_eq!(legacy.finish().resource_order.status, "unavailable");

        let mut no_link = TextComparator::default();
        no_link.local_event(
            &json!({"type":"user","data":{"text":"read","references":[],"images":[]}}),
        );
        no_link.agent_update(&update("user_message_chunk", "read"), "s");
        assert_eq!(no_link.finish().resource_order.status, "none");
    }

    #[test]
    fn tool_comparison_folds_updates_and_reports_only_fields_that_differ() {
        let mut comparison = TextComparator::default();
        for data in [
            json!({"sessionUpdate":"tool_call","toolCallId":"call-1","title":"Run test","kind":"execute","status":"pending","rawInput":{"command":"synthetic"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed","rawOutput":{"duration":1},"content":[{"type":"content","content":{"type":"text","text":"done"}}]}),
        ] {
            comparison.local_event(&json!({"type":"update","data":data}));
        }
        comparison.agent_update(&json!({"sessionId":"s","update":{
            "sessionUpdate":"tool_call","toolCallId":"call-1","title":"Run test","kind":"execute","status":"completed",
            "rawInput":{"command":"synthetic"},"rawOutput":{"duration":2},
            "content":[{"type":"content","content":{"type":"text","text":"done"}}]
        }}), "s");
        let result = comparison.finish();
        assert_eq!(result.tool_calls.status, "different");
        assert_eq!(result.tool_calls.different_fields, vec!["rawOutput"]);
        assert_eq!(
            (result.tool_calls.local_calls, result.tool_calls.agent_calls),
            (1, 1)
        );
        assert!(
            !serde_json::to_string(&result.tool_calls)
                .unwrap()
                .contains("synthetic")
        );
    }

    #[test]
    fn tool_comparison_distinguishes_missing_invalid_and_reordered_data() {
        fn call(id: &str) -> Value {
            json!({"sessionUpdate":"tool_call","toolCallId":id,"title":"x"})
        }
        let mut missing = TextComparator::default();
        missing.local_event(&json!({"type":"update","data":call("a")}));
        missing.agent_update(&json!({"sessionId":"s","update":call("a")}), "s");
        missing.agent_update(&json!({"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"a","rawInput":{"x":1}}}), "s");
        let result = missing.finish().tool_calls;
        assert_eq!(result.status, "partial");
        assert_eq!(result.missing_fields, vec!["rawInput"]);

        let mut invalid = TextComparator::default();
        invalid.local_event(&json!({"type":"update","data":{"sessionUpdate":"tool_call_update","toolCallId":"a","status":"completed"}}));
        invalid.agent_update(&json!({"sessionId":"s","update":call("a")}), "s");
        assert_eq!(invalid.finish().tool_calls.status, "unavailable");

        let mut reordered = TextComparator::default();
        for id in ["a", "b"] {
            reordered.local_event(&json!({"type":"update","data":call(id)}));
        }
        for id in ["b", "a"] {
            reordered.agent_update(&json!({"sessionId":"s","update":call(id)}), "s");
        }
        let result = reordered.finish().tool_calls;
        assert_eq!(result.status, "different");
        assert!(!result.same_call_order);
    }

    #[test]
    fn tool_comparison_fails_closed_on_duplicate_bad_or_excessive_calls() {
        let call = |id: &str| {
            json!({"type":"update","data":{
            "sessionUpdate":"tool_call","toolCallId":id,"title":"x"}})
        };
        let mut duplicate = TextComparator::default();
        duplicate.local_event(&call("same"));
        duplicate.local_event(&call("same"));
        assert_eq!(duplicate.finish().tool_calls.status, "unavailable");

        let mut invalid = TextComparator::default();
        invalid.local_event(&json!({"type":"update","data":{
            "sessionUpdate":"tool_call","toolCallId":"a","title":"x","content":"invalid"}}));
        assert_eq!(invalid.finish().tool_calls.status, "unavailable");

        let mut excessive = TextComparator::default();
        for index in 0..=MAX_TOOL_CALLS {
            excessive.local_event(&call(&format!("call-{index}")));
        }
        assert_eq!(excessive.finish().tool_calls.status, "unavailable");

        let mut wrong_session = TextComparator::default();
        wrong_session.agent_update(
            &json!({"sessionId":"other","update":{
            "sessionUpdate":"tool_call","toolCallId":"a","title":"x"}}),
            "s",
        );
        assert_eq!(wrong_session.finish().tool_calls.status, "unavailable");
    }

    #[test]
    fn tool_null_patches_do_not_erase_false_or_unreported_extension_fields() {
        let mut comparison = TextComparator::default();
        comparison.local_event(&json!({"type":"update","data":{
            "sessionUpdate":"tool_call","toolCallId":"a","title":"x",
            "rawOutput":false,"_meta":{"synthetic":true}}}));
        comparison.local_event(&json!({"type":"update","data":{
            "sessionUpdate":"tool_call_update","toolCallId":"a","rawOutput":null}}));
        comparison.agent_update(
            &json!({"sessionId":"s","update":{
            "sessionUpdate":"tool_call","toolCallId":"a","title":"x","rawOutput":false}}),
            "s",
        );
        let result = comparison.finish().tool_calls;
        assert_eq!(result.status, "matches");
        assert!(result.other_fields_uncompared);
    }

    #[test]
    fn tool_raw_object_partial_keys_are_distinct_from_changed_shared_values() {
        fn compare(local_raw: Value, agent_raw: Value) -> ToolComparison {
            let mut comparison = TextComparator::default();
            comparison.local_event(&json!({"type":"update","data":{
                "sessionUpdate":"tool_call","toolCallId":"a","title":"x","rawOutput":local_raw}}));
            comparison.agent_update(
                &json!({"sessionId":"s","update":{
                "sessionUpdate":"tool_call","toolCallId":"a","title":"x","rawOutput":agent_raw}}),
                "s",
            );
            comparison.finish().tool_calls
        }
        let partial = compare(json!({"shared":"same","local":1}), json!({"shared":"same"}));
        assert_eq!(partial.status, "partial");
        assert_eq!(partial.missing_fields, vec!["rawOutput"]);
        assert!(partial.different_fields.is_empty());

        let changed = compare(
            json!({"shared":"first","local":1}),
            json!({"shared":"second"}),
        );
        assert_eq!(changed.status, "different");
        assert_eq!(changed.different_fields, vec!["rawOutput"]);
        assert_eq!(changed.missing_fields, vec!["rawOutput"]);

        let incompatible = compare(json!({"shared":"same"}), json!("same"));
        assert_eq!(incompatible.status, "different");
        assert_eq!(incompatible.different_fields, vec!["rawOutput"]);
    }
}
