use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

use mcp_wire::protocol::types::TaskMetadata;
use mcp_wire::protocol::types::ToolAnnotations;
use mcp_wire::protocol::types::ToolExecution;

use super::Meta;
use super::capabilities::Icon;
use super::messages::ContentBlock;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(rename = "outputSchema", skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<ToolExecution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icons: Option<Vec<Icon>>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
}

impl ToolInfo {
    /// Parse and validate `_meta.ui` without dropping other tool metadata.
    pub fn ui(&self) -> Result<Option<super::apps::ToolUi>, crate::GuestError> {
        super::apps::tool_ui(self.meta.as_ref())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListToolsResult {
    #[serde(default)]
    pub tools: Vec<ToolInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolRequestParams {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Map<String, Value>>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskMetadata>,
}

impl CallToolRequestParams {
    pub(crate) fn into_value(self) -> Result<Value, serde_json::Error> {
        let mut object = Map::new();
        object.insert("name".to_owned(), Value::String(self.name));
        if let Some(arguments) = self.arguments {
            object.insert("arguments".to_owned(), Value::Object(arguments));
        }
        if let Some(meta) = self.meta {
            object.insert("_meta".to_owned(), meta);
        }
        if let Some(task) = self.task {
            object.insert("task".to_owned(), serde_json::to_value(task)?);
        }
        Ok(Value::Object(object))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ContentBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(
        default,
        deserialize_with = "mcp_wire::content::types::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub structured_content: Option<Value>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
}
