//! Printing a configuration without its secrets.

use super::Config;

impl Config {
    /// The config as TOML, with secrets replaced.
    pub fn redacted_toml(&self) -> String {
        let mut copy = self.clone();
        if !copy.auth.secret.is_empty() {
            copy.auth.secret = "<redacted>".to_string();
        }
        for key in &mut copy.auth.keys {
            key.key = "<redacted>".to_string();
        }
        if !copy.maintenance.s3.secret_access_key.is_empty() {
            copy.maintenance.s3.secret_access_key = "<redacted>".to_string();
        }
        for upstream in &mut copy.proxy.upstreams {
            for value in upstream.headers.values_mut() {
                *value = "<redacted>".to_string();
            }
        }
        // A fronted MCP server's environment is where its token lives, and it
        // was printed whole: `GITHUB_TOKEN = "ghp_..."` to anyone who could
        // read `/v1/config`. The names stay, since which variables a server is
        // given is the part worth seeing; every value goes, since nothing
        // here can tell a token from a path.
        for server in &mut copy.mcp.servers {
            for value in server.env.values_mut() {
                *value = "<redacted>".to_string();
            }
        }
        toml::to_string_pretty(&copy).unwrap_or_else(|e| format!("# could not render config: {e}"))
    }
}
