//! Checks an AI provider account by asking it for its model list, which costs nothing.

use reqwest::{redirect, Client, Url};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeSet, env, path::PathBuf, time::Duration};

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

struct Provider {
    id: &'static str,
    name: &'static str,
    key_vars: &'static [&'static str],
    base_url_vars: &'static [&'static str],
    default_base_url: Option<&'static str>,
}

/// Matches what `amplifier-runtime provider add` accepts and where it saves each value.
const PROVIDERS: &[Provider] = &[
    Provider {
        id: "anthropic",
        name: "Anthropic",
        key_vars: &["ANTHROPIC_API_KEY"],
        base_url_vars: &["ANTHROPIC_BASE_URL"],
        default_base_url: Some("https://api.anthropic.com"),
    },
    Provider {
        id: "openai",
        name: "OpenAI",
        key_vars: &["OPENAI_API_KEY"],
        base_url_vars: &["OPENAI_BASE_URL"],
        default_base_url: Some("https://api.openai.com/v1"),
    },
    Provider {
        id: "gemini",
        name: "Google Gemini",
        key_vars: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        base_url_vars: &["GEMINI_BASE_URL"],
        default_base_url: Some("https://generativelanguage.googleapis.com"),
    },
    Provider {
        id: "azure-openai",
        name: "Azure OpenAI",
        key_vars: &["AZURE_OPENAI_API_KEY"],
        base_url_vars: &["AZURE_OPENAI_BASE_URL", "AZURE_OPENAI_ENDPOINT"],
        default_base_url: None,
    },
    Provider {
        id: "vllm",
        name: "OpenAI-compatible server",
        key_vars: &["VLLM_API_KEY"],
        base_url_vars: &["VLLM_BASE_URL"],
        default_base_url: None,
    },
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: &'static str,
    pub name: &'static str,
    /// A key is saved. Its value never leaves this process.
    pub saved: bool,
    pub needs_address: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Model {
    pub id: String,
    pub name: String,
}

pub fn list() -> Vec<Connection> {
    let keys = saved_values();
    PROVIDERS
        .iter()
        .map(|provider| Connection {
            id: provider.id,
            name: provider.name,
            saved: first_value(provider.key_vars, &keys).is_some(),
            needs_address: provider.default_base_url.is_none(),
        })
        .collect()
}

/// Test an account the user is adding, before anything is saved.
pub async fn check_new(
    id: &str,
    api_key: &str,
    base_url: Option<&str>,
) -> Result<Vec<Model>, String> {
    let provider = find(id)?;
    let api_key = api_key.trim();
    if api_key.is_empty() || api_key.len() > 16_384 || api_key.chars().any(char::is_control) {
        return Err("Enter a valid API key".to_owned());
    }
    let base_url = base_url.map(str::trim).filter(|value| !value.is_empty());
    check(provider, api_key, base_url).await
}

/// Test a saved account. The address comes from the saved settings, never from the caller, so a
/// page cannot have a saved key sent somewhere else.
pub async fn check_saved(id: &str) -> Result<Vec<Model>, String> {
    let provider = find(id)?;
    let keys = saved_values();
    let api_key = first_value(provider.key_vars, &keys)
        .ok_or_else(|| format!("No {} key is saved on this computer", provider.name))?;
    let base_url = first_value(provider.base_url_vars, &keys);
    check(provider, &api_key, base_url.as_deref()).await
}

fn find(id: &str) -> Result<&'static Provider, String> {
    PROVIDERS
        .iter()
        .find(|provider| provider.id == id)
        .ok_or_else(|| "Studio cannot check this provider".to_owned())
}

async fn check(
    provider: &Provider,
    api_key: &str,
    base_url: Option<&str>,
) -> Result<Vec<Model>, String> {
    let base_url = base_url
        .or(provider.default_base_url)
        .ok_or_else(|| format!("Enter the address of your {}", provider.name))?;
    let url = models_url(provider.id, base_url)?;
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        // A redirect could carry the key to another server.
        .redirect(redirect::Policy::none())
        .build()
        .map_err(|error| format!("Could not prepare the check: {error}"))?;
    let request = client.get(url.clone());
    let request = match provider.id {
        "anthropic" => request
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01"),
        "gemini" => request.header("x-goog-api-key", api_key),
        "azure-openai" => request.header("api-key", api_key),
        _ => request.bearer_auth(api_key),
    };
    let host = url.host_str().unwrap_or("the provider").to_owned();
    let mut response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            format!("{host} did not answer in time")
        } else {
            format!("Could not reach {host}. Check the address and your network.")
        }
    })?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| format!("The answer from {host} was cut off"))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(format!("The answer from {host} was too large"));
        }
        body.extend_from_slice(&chunk);
    }
    let body = serde_json::from_slice::<Value>(&body).ok();
    if status != 200 {
        return Err(refusal(provider.name, status, body.as_ref(), api_key));
    }
    let body = body
        .ok_or_else(|| format!("{host} answered, but not with a model list. Check the address."))?;
    if provider.id == "azure-openai" {
        // Azure sessions use deployment names, which this list does not contain.
        return Ok(Vec::new());
    }
    models(provider.id, &body)
        .ok_or_else(|| format!("{host} answered, but not with a model list. Check the address."))
}

fn models_url(id: &str, base_url: &str) -> Result<Url, String> {
    let mut url = Url::parse(base_url.trim())
        .map_err(|_| "Enter a full address, starting with https://".to_owned())?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Enter a full address, starting with https://".to_owned());
    }
    let path = url.path().trim_end_matches('/').to_owned();
    let (path, query) = match id {
        "anthropic" => {
            let root = path.strip_suffix("/v1").unwrap_or(&path);
            (format!("{root}/v1/models"), Some("limit=1000"))
        }
        "gemini" => {
            let root = path.strip_suffix("/v1beta").unwrap_or(&path);
            (format!("{root}/v1beta/models"), Some("pageSize=1000"))
        }
        "azure-openai" => {
            let root = path.strip_suffix("/openai/v1").unwrap_or(&path);
            (format!("{root}/openai/v1/models"), None)
        }
        _ => (format!("{path}/models"), None),
    };
    url.set_path(&path);
    url.set_query(query);
    url.set_fragment(None);
    Ok(url)
}

fn refusal(name: &str, status: u16, body: Option<&Value>, api_key: &str) -> String {
    let summary = match status {
        401 => format!("{name} did not accept this key"),
        403 => format!("{name} accepted the key but refused access"),
        404 => format!("{name} has no model list at this address"),
        429 => format!("{name} says this account is over its limit"),
        500.. => format!("{name} is having problems ({status})"),
        _ => format!("{name} refused the check ({status})"),
    };
    let detail = body
        .and_then(|value| {
            value
                .pointer("/error/message")
                .or_else(|| value.get("message"))
        })
        .and_then(Value::as_str)
        .map(|detail| detail.replace(api_key, "[key]"))
        .map(|detail| detail.chars().take(300).collect::<String>())
        .filter(|detail| !detail.trim().is_empty());
    match detail {
        Some(detail) => format!("{summary}: {detail}"),
        None => summary,
    }
}

/// `None` means the answer was not a model list at all.
fn models(id: &str, body: &Value) -> Option<Vec<Model>> {
    let entries = body
        .get(if id == "gemini" { "models" } else { "data" })?
        .as_array()?;
    let mut seen = BTreeSet::new();
    Some(
        entries
            .iter()
            .filter_map(|entry| {
                let raw = entry
                    .get(if id == "gemini" { "name" } else { "id" })?
                    .as_str()?;
                let model = raw.strip_prefix("models/").unwrap_or(raw);
                let usable = match id {
                    "gemini" => {
                        entry["supportedGenerationMethods"]
                            .as_array()
                            .is_some_and(|methods| {
                                methods.iter().any(|item| item == "generateContent")
                            })
                    }
                    "openai" => !NOT_CONVERSATIONAL.iter().any(|word| model.contains(word)),
                    _ => true,
                };
                if !usable || model.is_empty() || !seen.insert(model.to_owned()) {
                    return None;
                }
                let name = entry
                    .get("display_name")
                    .or_else(|| entry.get("displayName"))
                    .and_then(Value::as_str)
                    .unwrap_or(model);
                Some(Model {
                    id: model.to_owned(),
                    name: name.to_owned(),
                })
            })
            .collect(),
    )
}

/// OpenAI lists every model it has; these cannot hold a session.
const NOT_CONVERSATIONAL: &[&str] = &[
    "embedding",
    "tts",
    "whisper",
    "transcribe",
    "dall-e",
    "image",
    "audio",
    "realtime",
    "moderation",
    "babbage",
    "davinci",
    "sora",
    "instruct",
];

fn saved_values() -> String {
    env::var_os("AMPLIFIER_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".amplifier")))
        .and_then(|home| std::fs::read_to_string(home.join("keys.env")).ok())
        .unwrap_or_default()
}

fn first_value(names: &[&str], keys: &str) -> Option<String> {
    names.iter().find_map(|name| {
        env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| crate::transcription::parse_env_value(keys, name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};

    #[test]
    fn addresses_work_with_or_without_the_version_path() {
        for (id, base, expected) in [
            (
                "anthropic",
                "https://api.anthropic.com",
                "https://api.anthropic.com/v1/models?limit=1000",
            ),
            (
                "anthropic",
                "https://proxy.test/a/v1/",
                "https://proxy.test/a/v1/models?limit=1000",
            ),
            (
                "openai",
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/models",
            ),
            (
                "gemini",
                "https://g.test/v1beta",
                "https://g.test/v1beta/models?pageSize=1000",
            ),
            (
                "azure-openai",
                "https://r.openai.azure.com/",
                "https://r.openai.azure.com/openai/v1/models",
            ),
            (
                "vllm",
                "http://localhost:8000/v1",
                "http://localhost:8000/v1/models",
            ),
        ] {
            assert_eq!(models_url(id, base).unwrap().as_str(), expected);
        }
        for bad in [
            "api.openai.com",
            "file:///etc/passwd",
            "https://user:pw@host.test",
        ] {
            assert!(models_url("openai", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_models_that_can_hold_a_session_are_offered() {
        let openai = json!({ "data": [{ "id": "gpt-6" }, { "id": "text-embedding-3" }, { "id": "gpt-6" }, {}] });
        assert_eq!(models("openai", &openai).unwrap().len(), 1);
        let gemini = json!({ "models": [
            { "name": "models/flash", "displayName": "Flash", "supportedGenerationMethods": ["generateContent"] },
            { "name": "models/embed", "supportedGenerationMethods": ["embedContent"] },
        ] });
        assert_eq!(
            models("gemini", &gemini).unwrap(),
            [Model {
                id: "flash".to_owned(),
                name: "Flash".to_owned()
            }]
        );
        assert!(models("vllm", &json!({ "ok": true })).is_none());
    }

    #[test]
    fn a_refusal_explains_itself_without_repeating_the_key() {
        let body = json!({ "error": { "message": "Incorrect API key provided: sk-secret." } });
        let message = refusal("OpenAI", 401, Some(&body), "sk-secret");
        assert_eq!(
            message,
            "OpenAI did not accept this key: Incorrect API key provided: [key]."
        );
    }

    fn answer_once(response: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..read]);
            }
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });
        (address, server)
    }

    #[tokio::test]
    async fn a_working_account_returns_its_models() {
        let (address, server) = answer_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 28\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":\"my-model\"}]}",
        );
        let found = check_new("vllm", "  secret ", Some(&address)).await;
        assert!(server
            .join()
            .unwrap()
            .to_lowercase()
            .contains("authorization: bearer secret"));
        assert_eq!(found.unwrap()[0].id, "my-model");
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_with_the_key() {
        let (address, server) = answer_once(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let error = check_new("vllm", "secret", Some(&address))
            .await
            .unwrap_err();
        server.join().unwrap();
        assert!(error.contains("302"), "{error}");
    }

    #[tokio::test]
    async fn servers_without_a_standard_address_ask_for_one() {
        let error = check_new("vllm", "secret", None).await.unwrap_err();
        assert!(error.contains("address"));
        assert!(check_new("unknown", "secret", None).await.is_err());
    }
}
