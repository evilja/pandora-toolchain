use reqwest::Client;
use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq)]
enum GitProvider {
    Forgejo,
    GitHub,
}

pub struct Forgejo {
    pub host: String,
    pub org: String,
    pub token: String,
    pub client: Client,
    provider: GitProvider,
}

impl Forgejo {
    pub fn new(forgejo_line: String, api_key: String) -> Result<Self, String> {
        if api_key.is_empty() {
            return Err("Repository API token is empty. Run /configure and enter the token in the repository step.".to_string());
        }
        let token = api_key;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::USER_AGENT,
            reqwest::header::HeaderValue::from_static("pandora-4-chiri"),
        );
        let client = Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| e.to_string())?;

        let (host, org) = parse_organization_url(&forgejo_line)?;
        let provider = if host == "https://github.com" || host == "http://github.com" {
            GitProvider::GitHub
        } else {
            GitProvider::Forgejo
        };
        Ok(Forgejo { host, org, token, client, provider })
    }

    pub async fn create_repo(&self, name: &str) -> Result<String, String> {
        let url = match self.provider {
            GitProvider::Forgejo => format!("{}/api/v1/orgs/{}/repos", self.host, self.org),
            GitProvider::GitHub => format!("https://api.github.com/orgs/{}/repos", self.org),
        };
        let body = serde_json::json!({
            "name": name,
            "auto_init": true,
            "private": false,
        });
        let resp = self.client.post(&url)
            .bearer_auth(&self.token)
            .json(&body)
            .send().await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        if status.is_success() {
            return Ok(format!("{}/{}/{}", self.host, self.org, name));
        }
        let text = body_excerpt(&resp.text().await.unwrap_or_default());
        if status.as_u16() == 409 {
            return Ok(format!("{}/{}/{}", self.host, self.org, name));
        }
        Err(format!("create_repo failed: {} {}", status, text))
    }

    pub async fn list_contents(&self, owner_repo: &str, path: &str) -> Result<Vec<String>, String> {
        let url = contents_url(self.provider, &self.host, owner_repo, path)?;
        let resp = self.client.get(url.clone())
            .bearer_auth(&self.token)
            .send().await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            let s = resp.status();
            let text = body_excerpt(&resp.text().await.unwrap_or_default());
            return Err(format!("list_contents failed: {} {}", s, text));
        }
        let json: Value = resp.json().await.map_err(|e| e.to_string())?;
        let arr = match json.as_array() {
            Some(a) => a,
            None => return Ok(Vec::new()),
        };
        let mut names: Vec<String> = Vec::new();
        for entry in arr {
            let name = entry.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let ty = entry.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if ty == "dir" || ty == "file" {
                names.push(name);
            }
        }
        Ok(names)
    }

    pub async fn create_file(&self, owner_repo: &str, path: &str, content_b64: &str, message: &str) -> Result<(), String> {
        let branch = self.default_branch(owner_repo).await?;
        let url = contents_url(self.provider, &self.host, owner_repo, path)?;
        let body = serde_json::json!({
            "content": content_b64,
            "message": message,
            "branch": branch,
        });
        let req = match self.provider {
            GitProvider::Forgejo => self.client.post(url.clone()),
            GitProvider::GitHub => self.client.put(url.clone()),
        };
        let resp = req.bearer_auth(&self.token)
            .json(&body)
            .send().await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            let s = resp.status();
            let text = body_excerpt(&resp.text().await.unwrap_or_default());
            return Err(format!("create_file failed ({}): {} {} (POST {})", path, s, text, url));
        }
        Ok(())
    }

    pub async fn get_file_sha(&self, owner_repo: &str, path: &str) -> Result<Option<String>, String> {
        let url = contents_url(self.provider, &self.host, owner_repo, path)?;
        let resp = self.client.get(url.clone())
            .bearer_auth(&self.token)
            .send().await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            let text = body_excerpt(&resp.text().await.unwrap_or_default());
            return Err(format!("get_file_sha failed ({}): {} {} (GET {})", path, status, text, url));
        }
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        let sha = body.get("sha").and_then(|v| v.as_str()).unwrap_or("").to_string();
        Ok(Some(sha))
    }

    pub async fn get_file_download_url(&self, owner_repo: &str, path: &str) -> Result<Option<String>, String> {
        let url = contents_url(self.provider, &self.host, owner_repo, path)?;
        let resp = self.client.get(url.clone())
            .bearer_auth(&self.token)
            .send().await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            let text = body_excerpt(&resp.text().await.unwrap_or_default());
            return Err(format!("get_file_download_url failed ({}): {} {} (GET {})", path, status, text, url));
        }
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        match body.get("download_url").and_then(|v| v.as_str()) {
            Some(download_url) if !download_url.is_empty() => Ok(Some(download_url.to_string())),
            _ => Err(format!("get_file_download_url: no download_url for {}", path)),
        }
    }

    pub async fn update_file(&self, owner_repo: &str, path: &str, content_b64: &str, sha: &str, message: &str) -> Result<(), String> {
        let branch = self.default_branch(owner_repo).await?;
        let url = contents_url(self.provider, &self.host, owner_repo, path)?;
        let body = serde_json::json!({
            "content": content_b64,
            "message": message,
            "sha": sha,
            "branch": branch,
        });
        let resp = self.client.put(url.clone())
            .bearer_auth(&self.token)
            .json(&body)
            .send().await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            let s = resp.status();
            let text = body_excerpt(&resp.text().await.unwrap_or_default());
            return Err(format!("update_file failed ({}): {} {} (PUT {})", path, s, text, url));
        }
        Ok(())
    }

    pub async fn upsert_file(&self, owner_repo: &str, path: &str, content_b64: &str, message: &str) -> Result<(), String> {
        match self.get_file_sha(owner_repo, path).await? {
            Some(sha) => self.update_file(owner_repo, path, content_b64, &sha, message).await,
            None => self.create_file(owner_repo, path, content_b64, message).await,
        }
    }

    async fn default_branch(&self, owner_repo: &str) -> Result<String, String> {
        let url = repo_api_url(self.provider, &self.host, owner_repo);
        let resp = self.client.get(&url)
            .bearer_auth(&self.token)
            .send().await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        if !status.is_success() {
            let text = body_excerpt(&resp.text().await.unwrap_or_default());
            return Err(format!("default_branch failed: {} {} (GET {})", status, text, url));
        }
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        let branch = body.get("default_branch").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if branch.is_empty() {
            return Err(format!("default_branch failed: no default_branch for {}", owner_repo));
        }
        Ok(branch)
    }

    pub async fn get_file_content(&self, owner_repo: &str, path: &str) -> Result<Option<(String, String)>, String> {
        let url = contents_url(self.provider, &self.host, owner_repo, path)?;
        let resp = self.client.get(url.clone())
            .bearer_auth(&self.token)
            .send().await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            let text = body_excerpt(&resp.text().await.unwrap_or_default());
            return Err(format!("get_file_content failed ({}): {} {} (GET {})", path, status, text, url));
        }
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        let sha = body.get("sha").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let inline = body.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let content = if !inline.trim().is_empty() {
            inline.trim_end().to_string()
        } else {
            let download_url = match body.get("download_url").and_then(|v| v.as_str()) {
                Some(u) if !u.is_empty() => u.to_string(),
                _ => return Err(format!("get_file_content: no inline content and no download_url for {}", path)),
            };
            let dl_resp = self.client.get(&download_url)
                .bearer_auth(&self.token)
                .send().await
                .map_err(|e| format!("get_file_content: download_url fetch failed ({}): {}", path, e))?;
            if !dl_resp.status().is_success() {
                let s = dl_resp.status();
                return Err(format!("get_file_content: download_url returned {} for {}", s, path));
            }
            let bytes = dl_resp.bytes().await
                .map_err(|e| format!("get_file_content: download_url body read failed ({}): {}", path, e))?;
            base64_encode_bytes(&bytes)
        };
        Ok(Some((content, sha)))
    }

    pub async fn delete_file(&self, owner_repo: &str, path: &str, sha: &str, message: &str) -> Result<(), String> {
        let branch = self.default_branch(owner_repo).await?;
        let url = contents_url(self.provider, &self.host, owner_repo, path)?;
        let body = serde_json::json!({
            "sha": sha,
            "message": message,
            "branch": branch,
        });
        let resp = self.client.delete(url.clone())
            .bearer_auth(&self.token)
            .json(&body)
            .send().await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            let s = resp.status();
            let text = body_excerpt(&resp.text().await.unwrap_or_default());
            return Err(format!("delete_file failed ({}): {} {} (DELETE {})", path, s, text, url));
        }
        Ok(())
    }

    pub async fn move_file(&self, owner_repo: &str, from_path: &str, to_path: &str, message: &str) -> Result<(), String> {
        let (content, sha) = match self.get_file_content(owner_repo, from_path).await? {
            Some(v) => v,
            None => return Err(format!("move_file: source not found: {}", from_path)),
        };
        self.create_file(owner_repo, to_path, &content, message).await?;
        self.delete_file(owner_repo, from_path, &sha, message).await?;
        Ok(())
    }

    pub async fn delete_repo(&self, owner_repo: &str) -> Result<(), String> {
        let url = repo_api_url(self.provider, &self.host, owner_repo);
        let resp = self.client.delete(&url)
            .bearer_auth(&self.token)
            .send().await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            let s = resp.status();
            let text = body_excerpt(&resp.text().await.unwrap_or_default());
            return Err(format!("delete_repo failed ({}): {} {} (DELETE {})", owner_repo, s, text, url));
        }
        Ok(())
    }
}

// Split a stored organization URL into the host API calls go to and the org path
// segment. Trailing slashes are ignored so `/configure` and a hand-edited meta
// line resolve the same way.
fn parse_organization_url(forgejo_line: &str) -> Result<(String, String), String> {
    let trimmed = forgejo_line.trim_end_matches('/');
    let scheme_end = trimmed.find("://").ok_or_else(|| {
        format!("forgejo line `{}` must start with `http://` or `https://`", trimmed)
    })?;
    let after_scheme = &trimmed[scheme_end + 3..];
    let slash_in_rest = after_scheme.find('/').ok_or_else(|| {
        format!(
            "forgejo line `{}` must include the org as a path segment, e.g. `https://git.example.com/MyOrg`",
            trimmed
        )
    })?;
    let host = trimmed[..scheme_end + 3 + slash_in_rest].to_string();
    let org = after_scheme[slash_in_rest + 1..].to_string();
    if org.is_empty() {
        return Err(format!("forgejo line `{}` has empty org", trimmed));
    }
    if org.contains('/') {
        return Err(format!(
            "forgejo line `{}` org must be a single path segment, got `{}`",
            trimmed, org
        ));
    }
    Ok((host, org))
}

// Channel meta keeps the repo URL from attach time. After the server organization
// moves to another host, API calls already follow the current host, so public
// links have to be rebuilt from that host while keeping the stored owner/repo.
pub fn repo_web_url(org_url: &str, owner: &str, repo: &str) -> Result<String, String> {
    let (host, _) = parse_organization_url(org_url)?;
    Ok(format!("{}/{}/{}", host, owner, repo))
}

// What of an error response is worth carrying in the error. A JSON answer is short and says what
// went wrong; a proxy or a block page in front of the host answers with a whole HTML document, and
// that went verbatim into a Discord message until it passed the 2000-character limit and the edit
// carrying it was refused — the command then never said anything at all. An HTML page is reduced
// to its <title>, and anything else to its first few hundred characters on one line.
const BODY_EXCERPT_CHARS: usize = 300;

fn body_excerpt(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if let (Some(open), Some(close)) = (lower.find("<title>"), lower.find("</title>")) {
        if open + 7 <= close {
            let title = text[open + 7..close].split_whitespace().collect::<Vec<_>>().join(" ");
            return format!("[HTML page: {}]", title.chars().take(BODY_EXCERPT_CHARS).collect::<String>());
        }
    }
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= BODY_EXCERPT_CHARS {
        return flat;
    }
    let cut: String = flat.chars().take(BODY_EXCERPT_CHARS).collect();
    format!("{}… ({} bytes)", cut, text.len())
}

fn repo_api_url(provider: GitProvider, host: &str, owner_repo: &str) -> String {
    match provider {
        GitProvider::Forgejo => format!("{}/api/v1/repos/{}", host, owner_repo),
        GitProvider::GitHub => format!("https://api.github.com/repos/{}", owner_repo),
    }
}

fn contents_url(provider: GitProvider, host: &str, owner_repo: &str, path: &str) -> Result<reqwest::Url, String> {
    let base = match provider {
        GitProvider::Forgejo => format!("{}/api/v1/repos/{}/contents/", host, owner_repo),
        GitProvider::GitHub => format!("https://api.github.com/repos/{}/contents/", owner_repo),
    };
    reqwest::Url::parse(&base)
        .and_then(|u| u.join(path))
        .map_err(|e| format!("invalid contents URL ({}): {}", path, e))
}

pub fn base64_encode(input: &str) -> String {
    base64_encode_bytes(input.as_bytes())
}

pub fn base64_encode_bytes(input: &[u8]) -> String {
    const ALPH: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let b0 = input[i];
        let b1 = input[i + 1];
        let b2 = input[i + 2];
        out.push(ALPH[(b0 >> 2) as usize] as char);
        out.push(ALPH[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(ALPH[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        out.push(ALPH[(b2 & 0x3F) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let b0 = input[i];
        out.push(ALPH[(b0 >> 2) as usize] as char);
        out.push(ALPH[((b0 & 0x03) << 4) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let b0 = input[i];
        let b1 = input[i + 1];
        out.push(ALPH[(b0 >> 2) as usize] as char);
        out.push(ALPH[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(ALPH[((b1 & 0x0F) << 2) as usize] as char);
        out.push('=');
    }
    out
}

#[cfg(test)]
mod excerpt_tests {
    use super::*;

    #[test]
    fn html_pages_are_reduced_to_their_title_and_long_bodies_are_cut() {
        let page = "<!DOCTYPE html><html><head><TITLE>\n  502 Bad Gateway\n</TITLE></head><body>".to_string() + &"x".repeat(5000);
        assert_eq!(body_excerpt(&page), "[HTML page: 502 Bad Gateway]");
        assert_eq!(body_excerpt("{\"message\":\"token is required\"}"), "{\"message\":\"token is required\"}");
        let long = "a ".repeat(1000);
        let cut = body_excerpt(&long);
        assert!(cut.chars().count() < 340, "{cut}");
        assert!(cut.ends_with("(2000 bytes)"));
    }

    #[test]
    fn repo_web_url_follows_the_current_organization_host() {
        assert_eq!(
            repo_web_url("https://git.akirasubs.com/AkiraSubs", "AkiraSubs", "show").unwrap(),
            "https://git.akirasubs.com/AkiraSubs/show"
        );
        assert_eq!(
            repo_web_url("https://git.akirasubs.com/AkiraSubs/", "AkiraSubs", "show").unwrap(),
            "https://git.akirasubs.com/AkiraSubs/show"
        );
        assert_eq!(
            repo_web_url("https://github.com/MyTeam", "MyTeam", "show").unwrap(),
            "https://github.com/MyTeam/show"
        );
    }
}
