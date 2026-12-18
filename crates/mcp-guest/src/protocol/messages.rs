use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use mcp_wire::content::annotations::Annotations;

use super::Meta;
use super::capabilities::Icon;
use super::object;
use super::resources::ResourceContents;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<Annotations>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<Annotations>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
    Audio {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<Annotations>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
    ResourceLink {
        uri: String,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none", rename = "mimeType")]
        mime_type: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        icons: Option<Vec<Icon>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<Annotations>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
    Resource {
        resource: ResourceContents,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<Annotations>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
}

fn icons_value(icons: Vec<Icon>) -> Result<Value, serde_json::Error> {
    let icons = icons.into_iter().map(Icon::into_value);
    icons.collect::<Result<_, _>>().map(Value::Array)
}

fn text_value(text: String, annotations: Option<Annotations>, meta: Option<Meta>) -> Value {
    object([
        ("type", Some("text".into())),
        ("text", Some(Value::String(text))),
        ("annotations", annotations.map(Annotations::into_value)),
        ("_meta", meta),
    ])
}

fn media_value(
    kind: &str,
    data: String,
    mime_type: String,
    annotations: Option<Annotations>,
    meta: Option<Meta>,
) -> Value {
    object([
        ("type", Some(kind.into())),
        ("data", Some(Value::String(data))),
        ("mimeType", Some(Value::String(mime_type))),
        ("annotations", annotations.map(Annotations::into_value)),
        ("_meta", meta),
    ])
}

impl ContentBlock {
    pub(crate) fn into_value(self) -> Result<Value, serde_json::Error> {
        Ok(match self {
            Self::Text {
                text,
                annotations,
                meta,
            } => text_value(text, annotations, meta),
            Self::Image {
                data,
                mime_type,
                annotations,
                meta,
            } => media_value("image", data, mime_type, annotations, meta),
            Self::Audio {
                data,
                mime_type,
                annotations,
                meta,
            } => media_value("audio", data, mime_type, annotations, meta),
            Self::ResourceLink {
                uri,
                name,
                title,
                description,
                mime_type,
                size,
                icons,
                annotations,
                meta,
            } => object([
                ("type", Some("resource_link".into())),
                ("uri", Some(Value::String(uri))),
                ("name", Some(Value::String(name))),
                ("title", title.map(Value::String)),
                ("description", description.map(Value::String)),
                ("mimeType", mime_type.map(Value::String)),
                ("size", size.map(Value::from)),
                ("icons", icons.map(icons_value).transpose()?),
                ("annotations", annotations.map(Annotations::into_value)),
                ("_meta", meta),
            ]),
            Self::Resource {
                resource,
                annotations,
                meta,
            } => object([
                ("type", Some("resource".into())),
                ("resource", Some(resource.into_value())),
                ("annotations", annotations.map(Annotations::into_value)),
                ("_meta", meta),
            ]),
        })
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            annotations: None,
            meta: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PromptMessage {
    pub role: Role,
    pub content: ContentBlock,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SamplingMessageContentBlock {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<Annotations>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<Annotations>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
    Audio {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<Annotations>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Map<String, serde_json::Value>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
    ToolResult {
        #[serde(rename = "toolUseId")]
        tool_use_id: String,
        content: Vec<ContentBlock>,
        #[serde(
            rename = "structuredContent",
            default,
            deserialize_with = "mcp_wire::content::types::present",
            skip_serializing_if = "Option::is_none"
        )]
        structured_content: Option<serde_json::Value>,
        #[serde(rename = "isError", skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Meta>,
    },
}

impl SamplingMessageContentBlock {
    pub(crate) fn into_value(self) -> Result<Value, serde_json::Error> {
        Ok(match self {
            Self::Text {
                text,
                annotations,
                meta,
            } => text_value(text, annotations, meta),
            Self::Image {
                data,
                mime_type,
                annotations,
                meta,
            } => media_value("image", data, mime_type, annotations, meta),
            Self::Audio {
                data,
                mime_type,
                annotations,
                meta,
            } => media_value("audio", data, mime_type, annotations, meta),
            Self::ToolUse {
                id,
                name,
                input,
                meta,
            } => object([
                ("type", Some("tool_use".into())),
                ("id", Some(Value::String(id))),
                ("name", Some(Value::String(name))),
                ("input", Some(Value::Object(input))),
                ("_meta", meta),
            ]),
            Self::ToolResult {
                tool_use_id,
                content,
                structured_content,
                is_error,
                meta,
            } => {
                let content = content.into_iter().map(ContentBlock::into_value);
                object([
                    ("type", Some("tool_result".into())),
                    ("toolUseId", Some(Value::String(tool_use_id))),
                    (
                        "content",
                        Some(Value::Array(content.collect::<Result<_, _>>()?)),
                    ),
                    ("structuredContent", structured_content),
                    ("isError", is_error.map(Value::Bool)),
                    ("_meta", meta),
                ])
            }
        })
    }
}
