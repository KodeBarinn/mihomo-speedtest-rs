use crate::Result;
use crate::config::{ClashConfig, ProxyConfig, ProxyParameters, ProxyType};
use base64::{Engine as _, engine::general_purpose};
use regex::Regex;
use tracing::{debug, info, warn};

/// Configuration loader for Clash config files
pub struct ConfigLoader {
    client: reqwest::Client,
}

impl ConfigLoader {
    /// Create a new config loader
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap();

        Self { client }
    }

    /// Load configuration from path (file or URL)
    pub async fn load_from_path(&self, path: &str) -> Result<Vec<ProxyConfig>> {
        info!("Loading configuration from: {}", path);

        if path.starts_with("http://") || path.starts_with("https://") {
            self.load_from_url(path).await
        } else {
            self.load_from_file(path).await
        }
    }

    /// Load configuration from multiple paths
    pub async fn load_from_paths(&self, paths: &str) -> Result<Vec<ProxyConfig>> {
        let mut all_proxies = Vec::new();

        for path in paths.split(',') {
            let path = path.trim();
            if path.is_empty() {
                continue;
            }

            match self.load_from_path(path).await {
                Ok(mut proxies) => {
                    info!("Loaded {} proxies from {}", proxies.len(), path);
                    all_proxies.append(&mut proxies);
                }
                Err(e) => {
                    warn!("Failed to load from {}: {}", path, e);
                }
            }
        }

        info!("Total loaded proxies: {}", all_proxies.len());
        Ok(all_proxies)
    }

    /// Load from URL
    async fn load_from_url(&self, url: &str) -> Result<Vec<ProxyConfig>> {
        debug!("Fetching config from URL: {}", url);

        let response = self.client.get(url).send().await?;
        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "HTTP error {}: {}",
                response.status(),
                response.status().canonical_reason().unwrap_or("Unknown")
            ));
        }

        let content = response.text().await?;
        self.parse_config(&content)
    }

    /// Load from file
    async fn load_from_file(&self, path: &str) -> Result<Vec<ProxyConfig>> {
        debug!("Loading config from file: {}", path);

        let content = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to read file {}: {}", path, e))?;

        self.parse_config(&content)
    }

    /// Parse configuration content
    fn parse_config(&self, content: &str) -> Result<Vec<ProxyConfig>> {
        // First try to decode as base64 (common for subscriptions)
        if let Ok(decoded_bytes) = general_purpose::STANDARD.decode(content.trim())
            && let Ok(decoded_content) = String::from_utf8(decoded_bytes)
        {
            debug!("Content appears to be base64 encoded, trying to parse decoded content");
            return self.parse_decoded_content(&decoded_content);
        }

        // If not base64, try to parse directly
        self.parse_decoded_content(content)
    }

    /// Parse decoded content (could be YAML, JSON, or proxy list)
    fn parse_decoded_content(&self, content: &str) -> Result<Vec<ProxyConfig>> {
        // Try YAML parsing with proxy extraction first
        if let Ok(proxies) = self.extract_proxies_from_yaml(content)
            && !proxies.is_empty()
        {
            debug!("Successfully extracted {} proxies from YAML", proxies.len());
            return Ok(proxies);
        }

        // Try full YAML structure parsing
        match serde_yaml::from_str::<ClashConfig>(content) {
            Ok(config) => {
                debug!("Successfully parsed as complete YAML config");
                Ok(config.proxies)
            }
            Err(yaml_err) => {
                debug!("Full YAML parsing failed: {}", yaml_err);

                // Try JSON
                match serde_json::from_str::<ClashConfig>(content) {
                    Ok(config) => {
                        debug!("Successfully parsed as JSON");
                        Ok(config.proxies)
                    }
                    Err(json_err) => {
                        debug!("JSON parsing failed: {}", json_err);

                        // Try parsing as a simple proxy list or subscription format
                        self.parse_subscription_content(content)
                    }
                }
            }
        }
    }

    /// Extract proxies from YAML by parsing just the proxies section
    fn extract_proxies_from_yaml(&self, content: &str) -> Result<Vec<ProxyConfig>> {
        // Parse as generic YAML value first
        let yaml_value: serde_yaml::Value = serde_yaml::from_str(content)?;

        // Extract the 'proxies' field
        if let Some(proxies_value) = yaml_value.get("proxies") {
            // Try to deserialize the proxies array
            let proxies: Vec<ProxyConfig> = serde_yaml::from_value(proxies_value.clone())
                .map_err(|e| anyhow::anyhow!("Failed to parse proxies section: {}", e))?;
            Ok(proxies)
        } else {
            Err(anyhow::anyhow!("No 'proxies' field found in YAML"))
        }
    }

    /// Parse subscription content (various proxy URL formats)
    fn parse_subscription_content(&self, content: &str) -> Result<Vec<ProxyConfig>> {
        let mut proxies = Vec::new();

        for (line_num, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            // Try to parse different proxy URL formats
            match self.parse_proxy_url(line, line_num + 1) {
                Ok(proxy) => proxies.push(proxy),
                Err(e) => {
                    debug!("Failed to parse line {}: {} ({})", line_num + 1, e, line);
                    // Try legacy format as fallback
                    match self.parse_proxy_line(line, line_num + 1) {
                        Ok(proxy) => proxies.push(proxy),
                        Err(e2) => warn!(
                            "Failed to parse line {} in any format: {} / {} ({})",
                            line_num + 1,
                            e,
                            e2,
                            line
                        ),
                    }
                }
            }
        }

        if proxies.is_empty() {
            return Err(anyhow::anyhow!("No valid proxies found in configuration"));
        }

        Ok(proxies)
    }

    /// Parse a single proxy line (basic implementation)
    fn parse_proxy_line(&self, line: &str, _line_num: usize) -> Result<ProxyConfig> {
        // This is a basic implementation - in a full version, you'd want more sophisticated parsing
        // Format: name = type, server, port, ...

        if let Some(caps) = Regex::new(r"^([^=]+)=\s*(.+)$")?.captures(line) {
            let name = caps[1].trim().to_string();
            let config_part = &caps[2];

            // Simple comma-separated parsing
            let parts: Vec<&str> = config_part.split(',').map(|s| s.trim()).collect();

            if parts.len() < 3 {
                return Err(anyhow::anyhow!("Insufficient proxy parameters"));
            }

            let proxy_type = parts[0]
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid proxy type"))?;
            let server = parts[1].to_string();
            let port: u16 = parts[2]
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid port"))?;

            return Ok(ProxyConfig::new(
                name,
                proxy_type,
                server,
                port,
                Default::default(),
            ));
        }

        Err(anyhow::anyhow!("Invalid proxy line format"))
    }

    /// Parse proxy URL in various formats (ss://, trojan://, vmess://, etc.)
    fn parse_proxy_url(&self, url: &str, _line_num: usize) -> Result<ProxyConfig> {
        if url.starts_with("ss://") {
            self.parse_shadowsocks_url(url)
        } else if url.starts_with("trojan://") {
            self.parse_trojan_url(url)
        } else if url.starts_with("vmess://") {
            self.parse_vmess_url(url)
        } else if url.starts_with("vless://") {
            self.parse_vless_url(url)
        } else if url.starts_with("hysteria://") {
            self.parse_hysteria_url(url)
        } else if url.starts_with("socks5://") || url.starts_with("socks://") {
            self.parse_socks_url(url)
        } else if url.starts_with("http://") || url.starts_with("https://") {
            // Don't parse HTTP URLs as proxy configs - they might be subscription URLs
            Err(anyhow::anyhow!("HTTP URLs are not proxy configurations"))
        } else {
            Err(anyhow::anyhow!("Unknown proxy URL format"))
        }
    }

    /// Decode a base64-encoded UTF-8 string, accepting standard/URL-safe and padded/unpadded variants.
    fn decode_base64_utf8(input: &str) -> Option<String> {
        let trimmed = input.trim();
        let candidates = [
            general_purpose::STANDARD.decode(trimmed),
            general_purpose::STANDARD_NO_PAD.decode(trimmed),
            general_purpose::URL_SAFE.decode(trimmed),
            general_purpose::URL_SAFE_NO_PAD.decode(trimmed),
        ];
        for decoded in candidates.into_iter().flatten() {
            if let Ok(s) = String::from_utf8(decoded) {
                return Some(s);
            }
        }
        None
    }

    /// Parse Shadowsocks URL format (plain, legacy full-base64, or SIP002 base64 userinfo)
    fn parse_shadowsocks_url(&self, url: &str) -> Result<ProxyConfig> {
        let url_without_scheme = url.strip_prefix("ss://").unwrap();

        // Split by # to get name
        let (config_part, name) = if let Some(hash_pos) = url_without_scheme.rfind('#') {
            let name = urlencoding::decode(&url_without_scheme[hash_pos + 1..])
                .map_err(|_| anyhow::anyhow!("Invalid URL encoding in name"))?;
            (&url_without_scheme[..hash_pos], name.to_string())
        } else {
            (url_without_scheme, "Shadowsocks".to_string())
        };

        // Try legacy full-base64 format: ss://BASE64(method:password@server:port)#name
        let decoded_config = if !config_part.contains('@') {
            Self::decode_base64_utf8(config_part).unwrap_or_else(|| config_part.to_string())
        } else {
            config_part.to_string()
        };

        // Parse [method:password | base64(method:password)]@server:port[/?plugin=...]
        if let Some(at_pos) = decoded_config.rfind('@') {
            let auth_part = &decoded_config[..at_pos];
            let server_part_raw = &decoded_config[at_pos + 1..];

            // Strip optional SIP002 query parameters (e.g., /?plugin=...) and trailing slash
            let server_part = server_part_raw
                .split('?')
                .next()
                .unwrap_or(server_part_raw)
                .trim_end_matches('/');

            // Parse server:port
            let (server, port) = if let Some(colon_pos) = server_part.rfind(':') {
                let server = server_part[..colon_pos].to_string();
                let port: u16 = server_part[colon_pos + 1..]
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Invalid port in Shadowsocks URL"))?;
                (server, port)
            } else {
                return Err(anyhow::anyhow!("Missing port in Shadowsocks URL"));
            };

            // Parse method:password (plain or SIP002 base64-encoded userinfo)
            let decoded_auth = if auth_part.contains(':') {
                auth_part.to_string()
            } else {
                let unescaped = urlencoding::decode(auth_part)
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| auth_part.to_string());
                Self::decode_base64_utf8(&unescaped).unwrap_or(unescaped)
            };

            let (cipher, password) = if let Some(colon_pos) = decoded_auth.find(':') {
                let cipher = decoded_auth[..colon_pos].to_string();
                let password = decoded_auth[colon_pos + 1..].to_string();
                (cipher, password)
            } else {
                return Err(anyhow::anyhow!("Invalid auth format in Shadowsocks URL"));
            };

            let config = ProxyParameters {
                cipher: Some(cipher),
                password: Some(password),
                ..Default::default()
            };

            Ok(ProxyConfig::new(
                name,
                ProxyType::Shadowsocks,
                server,
                port,
                config,
            ))
        } else {
            Err(anyhow::anyhow!("Invalid Shadowsocks URL format"))
        }
    }

    /// Parse Trojan URL format: trojan://password@server:port?params#name
    fn parse_trojan_url(&self, url: &str) -> Result<ProxyConfig> {
        let url_without_scheme = url.strip_prefix("trojan://").unwrap();

        // Split by # to get name
        let (config_part, name) = if let Some(hash_pos) = url_without_scheme.rfind('#') {
            let name = urlencoding::decode(&url_without_scheme[hash_pos + 1..])
                .map_err(|_| anyhow::anyhow!("Invalid URL encoding in name"))?;
            (&url_without_scheme[..hash_pos], name.to_string())
        } else {
            (url_without_scheme, "Trojan".to_string())
        };

        // Split by ? to get params
        let (auth_server_part, _params) = if let Some(question_pos) = config_part.find('?') {
            (
                &config_part[..question_pos],
                Some(&config_part[question_pos + 1..]),
            )
        } else {
            (config_part, None)
        };

        // Parse password@server:port
        if let Some(at_pos) = auth_server_part.rfind('@') {
            let password = auth_server_part[..at_pos].to_string();
            let server_part = &auth_server_part[at_pos + 1..];

            // Parse server:port
            let (server, port) = if let Some(colon_pos) = server_part.rfind(':') {
                let server = server_part[..colon_pos].to_string();
                let port: u16 = server_part[colon_pos + 1..]
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Invalid port in Trojan URL"))?;
                (server, port)
            } else {
                return Err(anyhow::anyhow!("Missing port in Trojan URL"));
            };

            let config = ProxyParameters {
                password: Some(password),
                tls: Some(true),              // Trojan always uses TLS
                skip_cert_verify: Some(true), // Common default for testing
                ..Default::default()
            };

            Ok(ProxyConfig::new(
                name,
                ProxyType::Trojan,
                server,
                port,
                config,
            ))
        } else {
            Err(anyhow::anyhow!("Invalid Trojan URL format"))
        }
    }

    /// Parse VMess URL format (base64 encoded JSON)
    fn parse_vmess_url(&self, url: &str) -> Result<ProxyConfig> {
        let url_without_scheme = url.strip_prefix("vmess://").unwrap();

        // VMess URLs are typically base64 encoded JSON
        let decoded_bytes = general_purpose::STANDARD
            .decode(url_without_scheme)
            .map_err(|_| anyhow::anyhow!("Invalid base64 in VMess URL"))?;
        let decoded_str = String::from_utf8(decoded_bytes)
            .map_err(|_| anyhow::anyhow!("Invalid UTF-8 in VMess URL"))?;

        // Parse as JSON
        let vmess_config: serde_json::Value = serde_json::from_str(&decoded_str)
            .map_err(|_| anyhow::anyhow!("Invalid JSON in VMess URL"))?;

        let name = vmess_config
            .get("ps")
            .and_then(|v| v.as_str())
            .unwrap_or("VMess")
            .to_string();

        let server = vmess_config
            .get("add")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing server in VMess config"))?
            .to_string();

        let port = vmess_config
            .get("port")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| anyhow::anyhow!("Missing port in VMess config"))?
            as u16;

        let uuid = vmess_config
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing UUID in VMess config"))?
            .to_string();

        let mut config = ProxyParameters {
            uuid: Some(uuid),
            ..Default::default()
        };

        if let Some(security) = vmess_config.get("scy").and_then(|v| v.as_str()) {
            config.security = Some(security.to_string());
        }

        if let Some(alter_id) = vmess_config.get("aid").and_then(|v| v.as_u64()) {
            config.alter_id = Some(alter_id as u32);
        }

        if let Some(network) = vmess_config.get("net").and_then(|v| v.as_str()) {
            config.network = Some(network.to_string());
        }

        if let Some(tls) = vmess_config.get("tls").and_then(|v| v.as_str()) {
            config.tls = Some(tls == "tls");
        }

        Ok(ProxyConfig::new(
            name,
            ProxyType::VMess,
            server,
            port,
            config,
        ))
    }

    /// Parse VLESS URL format
    fn parse_vless_url(&self, _url: &str) -> Result<ProxyConfig> {
        // VLESS parsing would be similar to VMess but with different parameters
        Err(anyhow::anyhow!("VLESS URL parsing not yet implemented"))
    }

    /// Parse Hysteria URL format
    fn parse_hysteria_url(&self, _url: &str) -> Result<ProxyConfig> {
        // Hysteria parsing would have its own format
        Err(anyhow::anyhow!("Hysteria URL parsing not yet implemented"))
    }

    /// Parse SOCKS URL format
    fn parse_socks_url(&self, url: &str) -> Result<ProxyConfig> {
        let url_without_scheme = if url.starts_with("socks5://") {
            url.strip_prefix("socks5://").unwrap()
        } else {
            url.strip_prefix("socks://").unwrap()
        };

        // Parse [username:password@]server:port
        let (auth, server_part) = if let Some(at_pos) = url_without_scheme.rfind('@') {
            (
                Some(&url_without_scheme[..at_pos]),
                &url_without_scheme[at_pos + 1..],
            )
        } else {
            (None, url_without_scheme)
        };

        // Parse server:port
        let (server, port) = if let Some(colon_pos) = server_part.rfind(':') {
            let server = server_part[..colon_pos].to_string();
            let port: u16 = server_part[colon_pos + 1..]
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid port in SOCKS URL"))?;
            (server, port)
        } else {
            return Err(anyhow::anyhow!("Missing port in SOCKS URL"));
        };

        let mut config = ProxyParameters::default();

        if let Some(auth_part) = auth
            && let Some(colon_pos) = auth_part.find(':')
        {
            config.username = Some(auth_part[..colon_pos].to_string());
            config.password = Some(auth_part[colon_pos + 1..].to_string());
        }

        Ok(ProxyConfig::new(
            format!("SOCKS5-{server}"),
            ProxyType::Socks5,
            server,
            port,
            config,
        ))
    }
}

impl Default for ConfigLoader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_shadowsocks_sip002_base64_userinfo() {
        let loader = ConfigLoader::new();
        // Matches issue #1 format: ss://<base64(method:password)>@host:port#<urlencoded_name>
        let url = "ss://YWVzLTEyOC1nY206ZjZjODExMGItMWM5Ni00NWMyLWIwOTktN2E1YzMzYjRmODM1@example.com:31001#%F0%9F%87%AD%F0%9F%87%B0%20%E9%A6%99%E6%B8%AF%2001";
        let proxy = loader
            .parse_shadowsocks_url(url)
            .expect("should parse SIP002 Shadowsocks URL with base64 userinfo");
        assert_eq!(proxy.server, "example.com");
        assert_eq!(proxy.port, 31001);
        assert_eq!(proxy.name, "🇭🇰 香港 01");
        assert_eq!(proxy.config.cipher.as_deref(), Some("aes-128-gcm"));
        assert_eq!(
            proxy.config.password.as_deref(),
            Some("f6c8110b-1c96-45c2-b099-7a5c33b4f835")
        );
    }

    #[test]
    fn test_parse_shadowsocks_sip002_unpadded_urlsafe_and_plugin_query() {
        let loader = ConfigLoader::new();
        // chacha20-ietf-poly1305:my_secret-pass -> base64url without padding
        let userinfo =
            general_purpose::URL_SAFE_NO_PAD.encode("chacha20-ietf-poly1305:my_secret-pass");
        let url = format!(
            "ss://{userinfo}@ss.example.org:8388/?plugin=obfs-local%3Bobfs%3Dhttp#TestNode"
        );
        let proxy = loader
            .parse_shadowsocks_url(&url)
            .expect("should parse SIP002 Shadowsocks URL with unpadded base64url and plugin query");
        assert_eq!(proxy.server, "ss.example.org");
        assert_eq!(proxy.port, 8388);
        assert_eq!(proxy.name, "TestNode");
        assert_eq!(
            proxy.config.cipher.as_deref(),
            Some("chacha20-ietf-poly1305")
        );
        assert_eq!(proxy.config.password.as_deref(), Some("my_secret-pass"));
    }

    #[test]
    fn test_parse_shadowsocks_legacy_full_base64_and_plain() {
        let loader = ConfigLoader::new();
        let legacy_b64 =
            general_purpose::STANDARD.encode("aes-256-gcm:secret@legacy.example.com:443");
        let legacy = loader
            .parse_shadowsocks_url(&format!("ss://{legacy_b64}#Legacy"))
            .expect("should parse legacy full-base64 Shadowsocks URL");
        assert_eq!(legacy.server, "legacy.example.com");
        assert_eq!(legacy.port, 443);
        assert_eq!(legacy.config.cipher.as_deref(), Some("aes-256-gcm"));
        assert_eq!(legacy.config.password.as_deref(), Some("secret"));

        let plain = loader
            .parse_shadowsocks_url("ss://aes-128-gcm:pass@plain.example.com:8443#Plain")
            .expect("should parse plain Shadowsocks URL");
        assert_eq!(plain.server, "plain.example.com");
        assert_eq!(plain.port, 8443);
        assert_eq!(plain.config.cipher.as_deref(), Some("aes-128-gcm"));
        assert_eq!(plain.config.password.as_deref(), Some("pass"));
    }
}
