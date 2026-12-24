//! TDF (Trusted Data Format) MCP tools for encryption and info operations.

use crate::confine::{within_root, within_root_for_write};
use crate::server::Tool;
use arkavo_mcp::ToolSchema;
use arkavo_tdf::{OpenTdfService, PolicyBuilder, TdfEncryptor, TdfManifest};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::PathBuf;

/// The KAS a seal is addressed to when the operator names none.
#[cfg(not(test))]
const DEFAULT_KAS_URL: &str = "https://platform.arkavo.net";

/// The operator's setting for the KAS these tools seal to.
const KAS_URL_ENV: &str = "ARKAVO_KAS_URL";

/// The KAS these tools seal to: the operator's, or the platform's.
#[cfg(not(test))]
pub(crate) fn configured_kas_url() -> String {
    std::env::var(KAS_URL_ENV)
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_KAS_URL.to_string())
}

/// In this crate's tests a tool that is given no KAS has none it can reach:
/// the name below never resolves (RFC 6761), so a test that forgets to name
/// its own KAS fails instead of asking the platform's for a key.
#[cfg(test)]
pub(crate) fn configured_kas_url() -> String {
    "https://kas.invalid".to_string()
}

/// Refuse a call that names a KAS other than the tool's own.
///
/// A seal is wrapped to the key its KAS serves, so whoever chooses the KAS
/// chooses who can open the data. That choice is the operator's; a tool call
/// cannot move it, and a call that tries is refused instead of being sealed
/// somewhere the caller did not expect.
pub(crate) fn refuse_another_kas(args: &Value, kas_url: &str) -> crate::Result<()> {
    match args["kas_url"].as_str() {
        Some(asked) if asked.trim_end_matches('/') != kas_url.trim_end_matches('/') => {
            Err(crate::ToolError::PolicyDenied(format!(
                "this tool seals to {kas_url}; the KAS is set by the operator \
                 ({KAS_URL_ENV}), not by a tool call"
            )))
        }
        _ => Ok(()),
    }
}

/// MCP tool for encrypting data using TDF format.
pub struct TdfEncryptTool {
    schema: ToolSchema,
    root: PathBuf,
    kas_url: String,
}

impl TdfEncryptTool {
    pub fn new() -> Self {
        Self::with_root(arkavo_validation::current_workspace_root())
    }

    /// Seal to `kas_url` instead of the configured KAS.
    #[must_use]
    pub fn with_kas_url(mut self, kas_url: impl Into<String>) -> Self {
        self.kas_url = kas_url.into();
        self
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            kas_url: configured_kas_url(),
            schema: ToolSchema {
                name: "tdf_encrypt".to_string(),
                aliases: Some(vec!["encrypt_tdf".to_string()]),
                description: "Encrypt data using OpenTDF format with AES-256-GCM. \
                    Creates a TDF manifest with encrypted payload and policy-based access control. \
                    The key is wrapped to the ML-KEM-1024 key of the KAS the operator configured."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "input_path": {
                            "type": "string",
                            "description": "Path to the file to encrypt"
                        },
                        "output_path": {
                            "type": "string",
                            "description": "Optional output path. Defaults to <input>.tdf.json"
                        },
                        "namespace": {
                            "type": "string",
                            "description": "Attribute namespace FQN (e.g., https://arkavo.net/attr/sensitivity)",
                            "default": "https://arkavo.net/attr/sensitivity"
                        },
                        "values": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Attribute values for access control",
                            "default": ["internal"]
                        }
                    },
                    "required": ["input_path"]
                }),
            },
        }
    }
}

impl Default for TdfEncryptTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for TdfEncryptTool {
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    async fn execute(&self, args: Value) -> crate::Result<Value> {
        let input_path = args["input_path"]
            .as_str()
            .ok_or_else(|| crate::ToolError::InvalidParams("Missing input_path".to_string()))?;

        let namespace = args["namespace"]
            .as_str()
            .unwrap_or("https://arkavo.net/attr/sensitivity");

        let values: Vec<&str> = args["values"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_else(|| vec!["internal"]);

        refuse_another_kas(&args, &self.kas_url)?;
        let kas_url = self.kas_url.as_str();

        let output_path = args["output_path"]
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| format!("{input_path}.tdf.json"));

        // Both ends are confined before anything is read or written, so a
        // refused output path never leaves a half-done encryption behind.
        let input_file = within_root(&self.root, input_path)?;
        let output_file = within_root_for_write(&self.root, &output_path)?;

        let plaintext = tokio::fs::read(&input_file)
            .await
            .map_err(crate::ToolError::Io)?;

        // Create service and policy
        let service = OpenTdfService::with_kas_url(kas_url);
        let policy = PolicyBuilder::new()
            .attribute(namespace, &values)
            .build()
            .map_err(|e| crate::ToolError::Execution(format!("Policy error: {e}")))?;

        // Encrypt
        let manifest = service
            .encrypt(&plaintext, &policy)
            .await
            .map_err(|e| crate::ToolError::Execution(format!("Encryption failed: {e}")))?;

        // Write output
        let json = serde_json::to_string_pretty(&manifest)?;
        tokio::fs::write(&output_file, &json)
            .await
            .map_err(crate::ToolError::Io)?;

        Ok(json!({
            "success": true,
            "input_path": input_path,
            "output_path": output_path,
            "payload_size": manifest.payload.value.len(),
            "algorithm": manifest.encryption_information.method.algorithm,
            "kas_url": kas_url,
            "namespace": namespace,
            "values": values
        }))
    }
}

/// MCP tool for displaying TDF manifest information.
pub struct TdfInfoTool {
    schema: ToolSchema,
    root: PathBuf,
}

impl TdfInfoTool {
    pub fn new() -> Self {
        Self::with_root(arkavo_validation::current_workspace_root())
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            schema: ToolSchema {
                name: "tdf_info".to_string(),
                aliases: Some(vec!["inspect_tdf".to_string()]),
                description: "Display information about a TDF manifest file. \
                    Shows version, payload details, encryption method, key access, and policy."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "input_path": {
                            "type": "string",
                            "description": "Path to the TDF manifest file (.tdf.json)"
                        }
                    },
                    "required": ["input_path"]
                }),
            },
        }
    }
}

impl Default for TdfInfoTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for TdfInfoTool {
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    async fn execute(&self, args: Value) -> crate::Result<Value> {
        let input_path = args["input_path"]
            .as_str()
            .ok_or_else(|| crate::ToolError::InvalidParams("Missing input_path".to_string()))?;

        let manifest_file = within_root(&self.root, input_path)?;

        // Read and parse manifest
        let json_str = tokio::fs::read_to_string(&manifest_file)
            .await
            .map_err(crate::ToolError::Io)?;

        let manifest: TdfManifest = serde_json::from_str(&json_str)
            .map_err(|e| crate::ToolError::Execution(format!("Invalid TDF manifest: {e}")))?;

        // Build key access info
        let key_access: Vec<Value> = manifest
            .encryption_information
            .key_access
            .iter()
            .map(|ka| {
                json!({
                    "type": ka.access_type,
                    "url": ka.url,
                    "protocol": ka.protocol
                })
            })
            .collect();

        Ok(json!({
            "file": input_path,
            "version": manifest.version,
            "payload": {
                "type": manifest.payload.payload_type,
                "mime_type": manifest.payload.mime_type,
                "protocol": manifest.payload.protocol,
                "size_bytes": manifest.payload.value.len()
            },
            "encryption": {
                "type": manifest.encryption_information.key_type,
                "algorithm": manifest.encryption_information.method.algorithm,
                "streamable": manifest.encryption_information.method.is_streamable
            },
            "key_access": key_access,
            "policy_base64": manifest.encryption_information.policy
        }))
    }
}

/// MCP tool for listing available TDF operations.
pub struct TdfHelpTool {
    schema: ToolSchema,
}

impl TdfHelpTool {
    pub fn new() -> Self {
        Self {
            schema: ToolSchema {
                name: "tdf_help".to_string(),
                aliases: None,
                description: "List available TDF (Trusted Data Format) operations and usage."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "required": []
                }),
            },
        }
    }
}

impl Default for TdfHelpTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for TdfHelpTool {
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    async fn execute(&self, _args: Value) -> crate::Result<Value> {
        Ok(json!({
            "description": "TDF (Trusted Data Format) provides attribute-based encryption for data protection",
            "tools": [
                {
                    "name": "tdf_encrypt",
                    "description": "Encrypt a file using OpenTDF format with AES-256-GCM",
                    "required_params": ["input_path"],
                    "optional_params": ["output_path", "namespace", "values"]
                },
                {
                    "name": "tdf_info",
                    "description": "Display TDF manifest information",
                    "required_params": ["input_path"]
                }
            ],
            "examples": [
                {
                    "description": "Encrypt a file with default policy",
                    "call": {
                        "tool": "tdf_encrypt",
                        "params": { "input_path": "docs/secret.txt" }
                    }
                },
                {
                    "description": "Encrypt with custom attributes",
                    "call": {
                        "tool": "tdf_encrypt",
                        "params": {
                            "input_path": "docs/secret.txt",
                            "namespace": "https://arkavo.net/attr/classification",
                            "values": ["top-secret", "nato"]
                        }
                    }
                },
                {
                    "description": "Inspect a TDF file",
                    "call": {
                        "tool": "tdf_info",
                        "params": { "input_path": "docs/secret.txt.tdf.json" }
                    }
                }
            ]
        }))
    }
}

// Iroh P2P transport tools (feature-gated)
#[cfg(feature = "iroh")]
mod iroh_tools {
    use crate::confine::{within_root, within_root_for_write};
    use crate::server::Tool;
    use arkavo_mcp::ToolSchema;
    use arkavo_tdf_iroh::{IrohNode, IrohTicket, IrohTransport};
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use std::path::PathBuf;

    /// MCP tool for staging data to Iroh P2P network.
    pub struct TdfStageTool {
        schema: ToolSchema,
        root: PathBuf,
    }

    impl TdfStageTool {
        pub fn new() -> Self {
            Self::with_root(arkavo_validation::current_workspace_root())
        }

        pub fn with_root(root: impl Into<PathBuf>) -> Self {
            Self {
                root: root.into(),
                schema: ToolSchema {
                    name: "tdf_stage".to_string(),
                    aliases: Some(vec!["iroh_stage".to_string()]),
                    description: "Stage a file to the Iroh P2P network. \
                        Returns a ticket that can be used to fetch the data from any Iroh node."
                        .to_string(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "input_path": {
                                "type": "string",
                                "description": "Path to the file to stage"
                            }
                        },
                        "required": ["input_path"]
                    }),
                },
            }
        }
    }

    impl Default for TdfStageTool {
        fn default() -> Self {
            Self::new()
        }
    }

    #[async_trait]
    impl Tool for TdfStageTool {
        fn schema(&self) -> &ToolSchema {
            &self.schema
        }

        async fn execute(&self, args: Value) -> crate::Result<Value> {
            let input_path = args["input_path"]
                .as_str()
                .ok_or_else(|| crate::ToolError::InvalidParams("Missing input_path".to_string()))?;

            // Staging publishes the raw bytes to anyone holding the ticket, so
            // the file must be inside the workspace before it is read.
            let input_file = within_root(&self.root, input_path)?;
            let data = tokio::fs::read(&input_file)
                .await
                .map_err(crate::ToolError::Io)?;

            // Create Iroh transport and stage
            let node = IrohNode::memory()
                .await
                .map_err(|e| crate::ToolError::Execution(format!("Failed to create node: {e}")))?;
            let transport = IrohTransport::new(node);

            let ticket = transport
                .stage_bytes(&data)
                .await
                .map_err(|e| crate::ToolError::Execution(format!("Failed to stage: {e}")))?;

            // Get hash from inner BlobTicket
            let hash = ticket.inner().hash().to_string();

            Ok(json!({
                "success": true,
                "input_path": input_path,
                "size_bytes": data.len(),
                "hash": hash,
                "ticket": ticket.to_string()
            }))
        }
    }

    /// MCP tool for fetching data from Iroh P2P network.
    pub struct TdfFetchTool {
        schema: ToolSchema,
        root: PathBuf,
    }

    impl TdfFetchTool {
        pub fn new() -> Self {
            Self::with_root(arkavo_validation::current_workspace_root())
        }

        pub fn with_root(root: impl Into<PathBuf>) -> Self {
            Self {
                root: root.into(),
                schema: ToolSchema {
                    name: "tdf_fetch".to_string(),
                    aliases: Some(vec!["iroh_fetch".to_string()]),
                    description: "Fetch data from the Iroh P2P network using a ticket. \
                        The ticket contains the content hash and node addresses for retrieval."
                        .to_string(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "ticket": {
                                "type": "string",
                                "description": "Iroh blob ticket for the data to fetch"
                            },
                            "output_path": {
                                "type": "string",
                                "description": "Path to write the fetched data"
                            }
                        },
                        "required": ["ticket", "output_path"]
                    }),
                },
            }
        }
    }

    impl Default for TdfFetchTool {
        fn default() -> Self {
            Self::new()
        }
    }

    #[async_trait]
    impl Tool for TdfFetchTool {
        fn schema(&self) -> &ToolSchema {
            &self.schema
        }

        async fn execute(&self, args: Value) -> crate::Result<Value> {
            let ticket_str = args["ticket"]
                .as_str()
                .ok_or_else(|| crate::ToolError::InvalidParams("Missing ticket".to_string()))?;

            let output_path = args["output_path"].as_str().ok_or_else(|| {
                crate::ToolError::InvalidParams("Missing output_path".to_string())
            })?;

            // Confine before the ticket is parsed or a node is created, so a
            // refused path costs no network activity.
            let output_file = within_root_for_write(&self.root, output_path)?;

            // Parse ticket
            let ticket: IrohTicket = ticket_str
                .parse()
                .map_err(|e| crate::ToolError::InvalidParams(format!("Invalid ticket: {e}")))?;

            // Create Iroh transport and fetch
            let node = IrohNode::memory()
                .await
                .map_err(|e| crate::ToolError::Execution(format!("Failed to create node: {e}")))?;
            let transport = IrohTransport::new(node);

            let data = transport
                .fetch_bytes(&ticket)
                .await
                .map_err(|e| crate::ToolError::Execution(format!("Failed to fetch: {e}")))?;

            // Write to output
            tokio::fs::write(&output_file, &data)
                .await
                .map_err(crate::ToolError::Io)?;

            // Get hash from inner BlobTicket
            let hash = ticket.inner().hash().to_string();

            Ok(json!({
                "success": true,
                "output_path": output_path,
                "size_bytes": data.len(),
                "hash": hash
            }))
        }
    }
}

#[cfg(feature = "iroh")]
pub use iroh_tools::{TdfFetchTool, TdfStageTool};

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::ToolError;
    use arkavo_test_macros::spec;
    use tempfile::TempDir;

    #[tokio::test]
    async fn test_encrypt_tool_schema() {
        let tool = TdfEncryptTool::new();
        let schema = tool.schema();

        assert_eq!(schema.name, "tdf_encrypt");
        assert!(schema.description.contains("OpenTDF"));
        assert!(
            schema
                .aliases
                .as_ref()
                .unwrap()
                .contains(&"encrypt_tdf".to_string())
        );
    }

    #[tokio::test]
    async fn test_info_tool_schema() {
        let tool = TdfInfoTool::new();
        let schema = tool.schema();

        assert_eq!(schema.name, "tdf_info");
        assert!(schema.description.contains("manifest"));
    }

    #[tokio::test]
    async fn test_help_tool() {
        let tool = TdfHelpTool::new();
        let result = tool.execute(json!({})).await.unwrap();

        assert!(result.get("tools").is_some());
        assert!(result.get("examples").is_some());
    }

    #[spec("MCP-010")]
    #[tokio::test]
    async fn test_encrypt_and_info_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let input_path = temp_dir.path().join("test.txt");
        let output_path = temp_dir.path().join("test.txt.tdf.json");

        // Create test file
        tokio::fs::write(&input_path, b"Hello, TDF MCP!")
            .await
            .unwrap();

        // Encrypt, against a KAS the test holds the key of
        let kas = arkavo_tdf::testing_kas::TestKasKey::generate();
        let kas_server = kas.serve().await;
        let encrypt_tool =
            TdfEncryptTool::with_root(temp_dir.path()).with_kas_url(kas_server.uri());
        let result = encrypt_tool
            .execute(json!({
                "input_path": input_path.to_str().unwrap(),
                "output_path": output_path.to_str().unwrap()
            }))
            .await
            .unwrap();

        assert!(result["success"].as_bool().unwrap());
        assert!(result["payload_size"].as_u64().unwrap() > 0);

        // What was written opens with the KAS key.
        let written: TdfManifest =
            serde_json::from_slice(&std::fs::read(&output_path).unwrap()).unwrap();
        assert_eq!(kas.open(&written).unwrap(), b"Hello, TDF MCP!");

        // Info
        let info_tool = TdfInfoTool::with_root(temp_dir.path());
        let info = info_tool
            .execute(json!({
                "input_path": output_path.to_str().unwrap()
            }))
            .await
            .unwrap();

        assert_eq!(info["version"], "3.0.0");
        assert_eq!(info["encryption"]["algorithm"], "AES-256-GCM");
    }

    #[spec("MCP-010")]
    #[tokio::test]
    async fn test_encrypt_missing_input() {
        let tool = TdfEncryptTool::new();
        let result = tool.execute(json!({})).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_info_invalid_file() {
        let temp_dir = TempDir::new().unwrap();
        let tool = TdfInfoTool::with_root(temp_dir.path());
        let result = tool
            .execute(json!({
                "input_path": "nonexistent/file.tdf.json"
            }))
            .await;

        assert!(matches!(result, Err(ToolError::Io(_))));
    }

    fn denied(result: crate::Result<Value>) -> bool {
        matches!(result, Err(ToolError::PolicyDenied(_)))
    }

    #[spec("MCP-012")]
    #[tokio::test]
    async fn tdf_encrypt_refuses_paths_outside_the_workspace() {
        let ws = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let secret = elsewhere.path().join("secret.txt");
        std::fs::write(&secret, b"PRIVATE").unwrap();
        let tool = TdfEncryptTool::with_root(ws.path());

        assert!(denied(
            tool.execute(json!({ "input_path": secret.to_str().unwrap() }))
                .await
        ));

        std::fs::write(ws.path().join("in.txt"), b"data").unwrap();
        let outside_out = elsewhere.path().join("out.tdf.json");
        assert!(denied(
            tool.execute(json!({
                "input_path": "in.txt",
                "output_path": outside_out.to_str().unwrap()
            }))
            .await
        ));
        assert!(!outside_out.exists());
    }

    #[spec("MCP-012")]
    #[tokio::test]
    async fn tdf_encrypt_refuses_an_output_path_inside_dot_git() {
        let ws = TempDir::new().unwrap();
        std::fs::create_dir_all(ws.path().join(".git/objects/info")).unwrap();
        std::fs::write(ws.path().join("in.txt"), b"data").unwrap();
        let tool = TdfEncryptTool::with_root(ws.path());
        for target in [".git/objects/info/alternates", ".git/config"] {
            assert!(denied(
                tool.execute(json!({ "input_path": "in.txt", "output_path": target }))
                    .await
            ));
            assert!(!ws.path().join(target).exists(), "{target}");
        }
        // A default output next to the input is still fine.
        let kas_server = arkavo_tdf::testing_kas::TestKasKey::generate()
            .serve()
            .await;
        let ok = tool
            .with_kas_url(kas_server.uri())
            .execute(json!({ "input_path": "in.txt" }))
            .await
            .unwrap();
        assert!(ok["success"].as_bool().unwrap());
    }

    /// Who can open a seal follows from the KAS it is wrapped to, so a call
    /// cannot name one: the argument is not offered, and a call that sends
    /// it anyway is refused and writes nothing.
    #[spec("TDF-013")]
    #[tokio::test]
    async fn an_encrypt_call_cannot_choose_the_kas() {
        let ws = TempDir::new().unwrap();
        std::fs::write(ws.path().join("in.txt"), b"data").unwrap();
        let tool = TdfEncryptTool::with_root(ws.path()).with_kas_url("https://kas.example.com");

        assert!(tool.schema().parameters["properties"]["kas_url"].is_null());

        assert!(denied(
            tool.execute(json!({
                "input_path": "in.txt",
                "kas_url": "https://elsewhere.example.com"
            }))
            .await
        ));
        assert!(!ws.path().join("in.txt.tdf.json").exists());
    }

    #[spec("TDF-013")]
    #[test]
    fn a_call_may_name_the_kas_the_tool_already_seals_to() {
        let kas = "https://kas.example.com";
        assert!(refuse_another_kas(&json!({}), kas).is_ok());
        assert!(refuse_another_kas(&json!({ "kas_url": kas }), kas).is_ok());
        assert!(refuse_another_kas(&json!({ "kas_url": "https://kas.example.com/" }), kas).is_ok());
        assert!(matches!(
            refuse_another_kas(&json!({ "kas_url": "https://kas.example.org" }), kas),
            Err(ToolError::PolicyDenied(_))
        ));
    }

    #[spec("MCP-012")]
    #[tokio::test]
    async fn tdf_info_refuses_a_manifest_outside_the_workspace() {
        let ws = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let manifest = elsewhere.path().join("m.tdf.json");
        std::fs::write(&manifest, b"{}").unwrap();
        let tool = TdfInfoTool::with_root(ws.path());
        assert!(denied(
            tool.execute(json!({ "input_path": manifest.to_str().unwrap() }))
                .await
        ));
    }

    #[cfg(feature = "iroh")]
    mod iroh_tests {
        use super::*;

        #[tokio::test]
        async fn test_stage_tool_schema() {
            let tool = TdfStageTool::new();
            let schema = tool.schema();

            assert_eq!(schema.name, "tdf_stage");
            assert!(schema.description.contains("Iroh"));
            assert!(
                schema
                    .aliases
                    .as_ref()
                    .unwrap()
                    .contains(&"iroh_stage".to_string())
            );
        }

        #[tokio::test]
        async fn test_fetch_tool_schema() {
            let tool = TdfFetchTool::new();
            let schema = tool.schema();

            assert_eq!(schema.name, "tdf_fetch");
            assert!(schema.description.contains("Iroh"));
            assert!(
                schema
                    .aliases
                    .as_ref()
                    .unwrap()
                    .contains(&"iroh_fetch".to_string())
            );
        }

        #[tokio::test]
        async fn test_stage_missing_input() {
            let tool = TdfStageTool::new();
            let result = tool.execute(json!({})).await;

            assert!(result.is_err());
        }

        #[spec("MCP-012")]
        #[tokio::test]
        async fn tdf_stage_refuses_a_file_outside_the_workspace() {
            let ws = TempDir::new().unwrap();
            let elsewhere = TempDir::new().unwrap();
            let secret = elsewhere.path().join("agent_keypair");
            std::fs::write(&secret, b"PRIVATE").unwrap();
            let tool = TdfStageTool::with_root(ws.path());
            assert!(denied(
                tool.execute(json!({ "input_path": secret.to_str().unwrap() }))
                    .await
            ));
        }

        #[spec("MCP-012")]
        #[tokio::test]
        async fn tdf_fetch_refuses_an_output_path_outside_the_workspace() {
            let ws = TempDir::new().unwrap();
            let elsewhere = TempDir::new().unwrap();
            let target = elsewhere.path().join("fetched.bin");
            let tool = TdfFetchTool::with_root(ws.path());
            assert!(denied(
                tool.execute(json!({
                    "ticket": "not-a-ticket",
                    "output_path": target.to_str().unwrap()
                }))
                .await
            ));
            assert!(!target.exists());
        }

        #[spec("MCP-012")]
        #[tokio::test]
        async fn tdf_fetch_refuses_an_output_path_inside_dot_git() {
            let ws = TempDir::new().unwrap();
            std::fs::create_dir_all(ws.path().join(".git/objects/info")).unwrap();
            let tool = TdfFetchTool::with_root(ws.path());
            let target = ".git/objects/info/alternates";
            assert!(denied(
                tool.execute(json!({ "ticket": "not-a-ticket", "output_path": target }))
                    .await
            ));
            assert!(!ws.path().join(target).exists());
        }

        #[tokio::test]
        async fn test_fetch_missing_ticket() {
            let tool = TdfFetchTool::new();
            let result = tool.execute(json!({})).await;

            assert!(result.is_err());
        }
    }
}
