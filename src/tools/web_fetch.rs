use super::*;
use std::time::Duration;

/// Загрузка страницы или документа по ссылке: HTML превращается в markdown,
/// длинный текст читается постранично через `offset`.
pub struct WebFetchTool;

const DEFAULT_MAX_CHARS: usize = 20_000;
const MAX_CHARS_CEILING: usize = 100_000;
const MAX_BODY_BYTES: usize = 5 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ERROR_EXCERPT_CHARS: usize = 2000;

/// Теги, чьё содержимое для модели шум.
const SKIPPED_TAGS: [&str; 5] = ["script", "style", "noscript", "svg", "iframe"];

#[async_trait]
impl Tool for WebFetchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "web_fetch".to_string(),
            description: "Fetch a web page or document by URL (http/https, GET only). HTML is converted to markdown; text, JSON and XML are returned as is. Long content is read page by page: the result header tells you the offset for the next call. This tool does not search the web — it needs a URL."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "Absolute http:// or https:// URL"
                    },
                    "max_chars": {
                        "type": "number",
                        "description": "Max characters to return (default 20000, at most 100000)"
                    },
                    "offset": {
                        "type": "number",
                        "description": "Character offset to start from, for reading long pages in parts (default 0)"
                    }
                },
                "required": ["url"]
            }),
        }
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let Some(raw_url) = args["url"].as_str().filter(|u| !u.trim().is_empty()) else {
            return ToolResult::error("Missing 'url' argument");
        };
        let max_chars = number_arg(&args, "max_chars")
            .filter(|&v| v > 0)
            .map_or(DEFAULT_MAX_CHARS, |v| (v as usize).min(MAX_CHARS_CEILING));
        let offset = number_arg(&args, "offset")
            .filter(|&v| v > 0)
            .map_or(0, |v| v as usize);

        let client = match build_client() {
            Ok(client) => client,
            Err(message) => return ToolResult::error(&message),
        };
        run(&client, raw_url.trim(), max_chars, offset).await
    }
}

/// Принимает целые и дробные числа: модель иногда пишет `20000.0`.
fn number_arg(args: &Value, key: &str) -> Option<i64> {
    args[key]
        .as_i64()
        .or_else(|| args[key].as_f64().map(|f| f as i64))
}

fn build_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("pooprusteek/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TOTAL_TIMEOUT)
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {}", describe_error(&e)))
}

/// Только http и https: `file://` и прочее читать не даём.
fn parse_url(raw: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw).map_err(|e| format!("Invalid URL '{raw}': {e}"))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        other => Err(format!(
            "Unsupported URL scheme '{other}': only http and https are allowed"
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handling {
    Html,
    Text,
}

/// Как обрабатывать тело по заголовку `Content-Type`. Пустой заголовок — текст.
fn handling_for(content_type: &str) -> Result<Handling, String> {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "" | "application/json" | "application/xml" => Ok(Handling::Text),
        "text/html" | "application/xhtml+xml" => Ok(Handling::Html),
        e if e.starts_with("text/") || e.ends_with("+json") || e.ends_with("+xml") => {
            Ok(Handling::Text)
        }
        _ => Err(format!("unsupported content type: {content_type}")),
    }
}

struct Fetched {
    final_url: String,
    status: reqwest::StatusCode,
    content_type: String,
    body: Vec<u8>,
    body_cut: bool,
}

/// Цепочка причин ошибки: в самой `reqwest::Error` нет ни «dns», ни «refused».
fn describe_error(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

async fn fetch(client: &reqwest::Client, url: reqwest::Url) -> Result<Fetched, String> {
    let mut response = client
        .get(url)
        .header(
            reqwest::header::ACCEPT,
            "text/html,application/xhtml+xml,text/*;q=0.9,application/json;q=0.8,*/*;q=0.1",
        )
        .send()
        .await
        .map_err(|e| format!("Request failed: {}", describe_error(&e)))?;

    let final_url = response.url().to_string();
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();

    // Читаем потоком и останавливаемся на пределе: страница может быть любого размера.
    let mut body = Vec::new();
    let mut body_cut = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("Failed to read the response body: {}", describe_error(&e)))?
    {
        let room = MAX_BODY_BYTES - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            body_cut = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }

    Ok(Fetched {
        final_url,
        status,
        content_type,
        body,
        body_cut,
    })
}

fn html_to_markdown(html: &str) -> Result<String, String> {
    htmd::HtmlToMarkdown::builder()
        .skip_tags(SKIPPED_TAGS.to_vec())
        .build()
        .convert(html)
        .map_err(|e| format!("Failed to convert HTML: {e}"))
}

/// Тело в читаемый текст. Разбор HTML грузит процессор — уходит с асинхронного исполнителя.
async fn body_to_text(body: &[u8], handling: Handling) -> Result<String, String> {
    let text = crate::util::decode_process_output(body).into_owned();
    match handling {
        Handling::Text => Ok(text),
        Handling::Html => tokio::task::spawn_blocking(move || html_to_markdown(&text))
            .await
            .unwrap_or_else(|e| Err(format!("Internal error converting HTML: {e}"))),
    }
}

/// Подряд идущие пустые строки — в одну; хвостовые пробелы и края снимаются.
fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut after_blank = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            after_blank = true;
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
            if after_blank {
                out.push('\n');
            }
        }
        out.push_str(line.trim_end());
        after_blank = false;
    }
    out
}

/// Срез по символам, а не по байтам: границы берутся из `char_indices`.
fn slice_chars(text: &str, offset: usize, max_chars: usize) -> &str {
    let start = text
        .char_indices()
        .nth(offset)
        .map_or(text.len(), |(index, _)| index);
    let rest = &text[start..];
    let end = rest
        .char_indices()
        .nth(max_chars)
        .map_or(rest.len(), |(index, _)| index);
    &rest[..end]
}

async fn run(
    client: &reqwest::Client,
    raw_url: &str,
    max_chars: usize,
    offset: usize,
) -> ToolResult {
    let url = match parse_url(raw_url) {
        Ok(url) => url,
        Err(message) => return ToolResult::error(&message),
    };
    let fetched = match fetch(client, url).await {
        Ok(fetched) => fetched,
        Err(message) => return ToolResult::error(&message),
    };

    let handling = handling_for(&fetched.content_type);

    if fetched.status.is_client_error() || fetched.status.is_server_error() {
        let excerpt = match handling {
            Ok(handling) => body_to_text(&fetched.body, handling)
                .await
                .unwrap_or_default(),
            Err(_) => String::new(),
        };
        let excerpt =
            slice_chars(&collapse_blank_lines(&excerpt), 0, ERROR_EXCERPT_CHARS).to_string();
        return ToolResult::error(&format!(
            "HTTP {} for {}\n{excerpt}",
            fetched.status, fetched.final_url
        ));
    }

    let handling = match handling {
        Ok(handling) => handling,
        Err(message) => return ToolResult::error(&message),
    };
    let text = match body_to_text(&fetched.body, handling).await {
        Ok(text) => collapse_blank_lines(&text),
        Err(message) => return ToolResult::error(&message),
    };

    let total = text.chars().count();
    if offset > 0 && offset >= total {
        return ToolResult::error(&format!(
            "offset {offset} is past the end of the text ({total} characters)"
        ));
    }
    let shown = slice_chars(&text, offset, max_chars);
    let end = offset + shown.chars().count();

    let mut header = format!(
        "URL: {}\nStatus: {}\nContent-Type: {}\nLength: {total} characters, showing {offset}-{end}\n",
        fetched.final_url,
        fetched.status,
        if fetched.content_type.is_empty() {
            "(none)"
        } else {
            &fetched.content_type
        },
    );
    if fetched.body_cut {
        header.push_str("Note: the page was cut at 5 MB, the text ends early\n");
    }
    if end < total {
        header.push_str(&format!(
            "More remains: call again with offset={end} to continue\n"
        ));
    }
    ToolResult::success(&format!("{header}\n{shown}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn http_and_https_urls_are_accepted() {
        assert!(parse_url("http://example.com/a?b=1").is_ok());
        assert!(parse_url("https://example.com").is_ok());
    }

    #[test]
    fn file_and_ftp_urls_are_refused() {
        for raw in [
            "file:///etc/passwd",
            "ftp://example.com/x",
            "data:text/plain,hi",
        ] {
            let error = parse_url(raw).unwrap_err();
            assert!(error.contains("Unsupported URL scheme"), "{raw}: {error}");
        }
    }

    #[test]
    fn garbage_instead_of_a_url_is_refused() {
        assert!(parse_url("not a url").is_err());
        assert!(parse_url("example.com/page").is_err());
    }

    #[test]
    fn html_content_types_go_to_markdown_conversion() {
        assert_eq!(handling_for("text/html"), Ok(Handling::Html));
        assert_eq!(handling_for("Text/HTML; charset=UTF-8"), Ok(Handling::Html));
        assert_eq!(handling_for("application/xhtml+xml"), Ok(Handling::Html));
    }

    #[test]
    fn text_json_and_xml_content_types_pass_through() {
        for ct in [
            "text/plain",
            "text/css; charset=utf-8",
            "application/json",
            "application/xml",
            "application/ld+json",
            "application/atom+xml",
            "",
        ] {
            assert_eq!(handling_for(ct), Ok(Handling::Text), "{ct}");
        }
    }

    #[test]
    fn binary_content_types_are_unsupported() {
        for ct in [
            "application/pdf",
            "image/png",
            "application/zip",
            "video/mp4",
        ] {
            let error = handling_for(ct).unwrap_err();
            assert_eq!(error, format!("unsupported content type: {ct}"));
        }
    }

    #[test]
    fn conversion_drops_scripts_and_styles_but_keeps_headings_and_links() {
        let html = "<html><head><style>body{color:red}</style><script>var secret=1;</script></head>\
            <body><h1>Заголовок</h1><p>Текст со <a href=\"https://example.com/x\">ссылкой</a>.</p>\
            <noscript>enable js</noscript><svg><text>vector</text></svg>\
            <iframe src=\"https://ads.example\">frame</iframe></body></html>";
        let markdown = html_to_markdown(html).unwrap();
        assert!(markdown.contains("# Заголовок"), "{markdown}");
        assert!(
            markdown.contains("[ссылкой](https://example.com/x)"),
            "{markdown}"
        );
        for noise in ["secret", "color:red", "enable js", "vector", "frame"] {
            assert!(!markdown.contains(noise), "{noise} in {markdown}");
        }
    }

    #[test]
    fn slicing_counts_characters_not_bytes() {
        let text = "привет, мир! 😀 конец";
        assert_eq!(slice_chars(text, 0, 6), "привет");
        assert_eq!(slice_chars(text, 8, 3), "мир");
        assert_eq!(slice_chars(text, 13, 1), "😀");
        assert_eq!(slice_chars(text, 15, 100), "конец");
    }

    #[test]
    fn slicing_past_the_end_yields_empty_text() {
        assert_eq!(slice_chars("ёж", 5, 10), "");
        assert_eq!(slice_chars("ёж", 0, 0), "");
        assert_eq!(slice_chars("ёж", 1, 10), "ж");
    }

    #[test]
    fn runs_of_blank_lines_collapse_to_one() {
        let text = "\n\nпервая\n\n\n\nвторая\n   \nтретья  \nчетвёртая\n\n\n";
        assert_eq!(
            collapse_blank_lines(text),
            "первая\n\nвторая\n\nтретья\nчетвёртая"
        );
    }

    /// Локальный сервер на один ответ за соединение; маршруты зашиты в тесте.
    async fn spawn_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 2048];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buffer[..n]),
                        }
                    }
                    let request = String::from_utf8_lossy(&request).into_owned();
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let (status, content_type, extra, body): (&str, &str, &str, Vec<u8>) =
                        match path.as_str() {
                            "/page" => (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "",
                                "<html><body><script>alert(1)</script><h1>Привет</h1>\
                                 <p>Абзац <a href=\"/x\">ссылка</a></p></body></html>"
                                    .as_bytes()
                                    .to_vec(),
                            ),
                            "/old" => {
                                ("302 Found", "text/plain", "Location: /page\r\n", Vec::new())
                            }
                            "/loop" => {
                                ("302 Found", "text/plain", "Location: /loop\r\n", Vec::new())
                            }
                            "/pdf" => ("200 OK", "application/pdf", "", b"%PDF-1.4".to_vec()),
                            "/big" => (
                                "200 OK",
                                "text/plain",
                                "",
                                vec![b'a'; MAX_BODY_BYTES + 1000],
                            ),
                            "/ua" => ("200 OK", "text/plain", "", request.clone().into_bytes()),
                            _ => (
                                "404 Not Found",
                                "text/html",
                                "",
                                "<html><body><h1>Нет такой страницы</h1></body></html>"
                                    .as_bytes()
                                    .to_vec(),
                            ),
                        };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        format!("http://{address}")
    }

    /// Без системного прокси: иначе запрос к 127.0.0.1 мог бы уйти в обход сервера теста.
    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .user_agent(concat!("pooprusteek/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
            .timeout(TOTAL_TIMEOUT)
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn an_html_page_is_fetched_and_shown_as_markdown_with_a_header() {
        let base = spawn_server().await;
        let result = run(&test_client(), &format!("{base}/page"), 20_000, 0).await;
        assert!(!result.is_error, "{}", result.content);
        let content = &result.content;
        assert!(
            content.starts_with(&format!("URL: {base}/page\nStatus: 200 OK\n")),
            "{content}"
        );
        assert!(
            content.contains("Content-Type: text/html; charset=utf-8"),
            "{content}"
        );
        assert!(content.contains("# Привет"), "{content}");
        assert!(content.contains("[ссылка]"), "{content}");
        assert!(!content.contains("alert"), "{content}");
        assert!(!content.contains("More remains"), "{content}");
    }

    #[tokio::test]
    async fn a_long_page_is_read_in_parts_via_offset() {
        let base = spawn_server().await;
        let first = run(&test_client(), &format!("{base}/page"), 5, 0).await;
        assert!(first.content.contains("showing 0-5"), "{}", first.content);
        assert!(
            first.content.contains("call again with offset=5"),
            "{}",
            first.content
        );

        let second = run(&test_client(), &format!("{base}/page"), 5, 5).await;
        assert!(
            second.content.contains("showing 5-10"),
            "{}",
            second.content
        );
        assert!(!second.is_error);
    }

    #[tokio::test]
    async fn an_offset_past_the_end_is_an_error() {
        let base = spawn_server().await;
        let result = run(&test_client(), &format!("{base}/page"), 100, 100_000).await;
        assert!(result.is_error);
        assert!(
            result.content.contains("past the end"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn a_missing_page_is_an_error_with_code_and_text() {
        let base = spawn_server().await;
        let result = run(&test_client(), &format!("{base}/nowhere"), 20_000, 0).await;
        assert!(result.is_error);
        assert!(
            result.content.starts_with("HTTP 404 Not Found for "),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("Нет такой страницы"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn a_redirect_is_followed_and_the_final_url_is_reported() {
        let base = spawn_server().await;
        let result = run(&test_client(), &format!("{base}/old"), 20_000, 0).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.starts_with(&format!("URL: {base}/page\n")),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn an_endless_redirect_chain_is_an_error() {
        let base = spawn_server().await;
        let result = run(&test_client(), &format!("{base}/loop"), 20_000, 0).await;
        assert!(result.is_error);
        assert!(
            result.content.contains("Request failed"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn a_pdf_is_refused_as_an_unsupported_content_type() {
        let base = spawn_server().await;
        let result = run(&test_client(), &format!("{base}/pdf"), 20_000, 0).await;
        assert!(result.is_error);
        assert_eq!(result.content, "unsupported content type: application/pdf");
    }

    #[tokio::test]
    async fn a_body_over_the_cap_is_cut_and_the_header_says_so() {
        let base = spawn_server().await;
        let result = run(&test_client(), &format!("{base}/big"), 10, 0).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("cut at 5 MB"), "{}", result.content);
        assert!(
            result
                .content
                .contains(&format!("Length: {MAX_BODY_BYTES} characters")),
            "{}",
            &result.content[..200]
        );
    }

    #[tokio::test]
    async fn the_user_agent_names_only_the_program_and_its_version() {
        let base = spawn_server().await;
        let result = run(&test_client(), &format!("{base}/ua"), 20_000, 0).await;
        let expected = format!("user-agent: pooprusteek/{}", env!("CARGO_PKG_VERSION"));
        assert!(
            result.content.to_ascii_lowercase().contains(&expected),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn execute_without_a_url_reports_the_missing_argument() {
        let result = WebFetchTool.execute(serde_json::json!({})).await;
        assert!(result.is_error);
        assert!(result.content.contains("Missing 'url'"));
    }

    #[tokio::test]
    async fn execute_refuses_a_file_url_without_touching_the_network() {
        let result = WebFetchTool
            .execute(serde_json::json!({ "url": "file:///etc/hosts" }))
            .await;
        assert!(result.is_error);
        assert!(
            result.content.contains("Unsupported URL scheme"),
            "{}",
            result.content
        );
    }
}
