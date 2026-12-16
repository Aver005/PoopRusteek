//! Кем мы представляемся DeepSeek. Сервер режет старые клиенты по этим
//! заголовкам (`40005 CLIENT_VERSION_TOO_LOW`), поэтому они сверены с живым вебом.

use reqwest::header::{HeaderMap, HeaderValue};

/// Версия веб-клиента chat.deepseek.com на 2026-12-14 (`clientVersion` в main.js).
/// От версии зависит и форма ответов, поэтому её не выдумывают, а снимают с сайта.
pub const DEFAULT_CLIENT_VERSION: &str = "2.10.2";
/// Порога для веба до авторизации не нашлось (перебор протухшим токеном,
/// 2026-09-24); у `android` мы стояли ровно на нём (1.8.0).
const PLATFORM: &str = "web";
const BUNDLE_ID: &str = "com.deepseek.chat";
const LOCALE: &str = "en_US";

/// Код отказа, которым сервер встречает слишком старый клиент.
const CLIENT_VERSION_TOO_LOW: i64 = 40005;
/// Код отказа для протухшего или чужого токена.
const INVALID_TOKEN: i64 = 40003;
/// `biz_code` заглушённого аккаунта: приходит с 200 OK, `/users/current` при этом в порядке.
pub(super) const MUTED: i64 = 5;
pub(super) const MUTED_HINT: &str = "DeepSeek has temporarily muted this account, usually after parallel or too frequent requests. Wait before sending again; the web chat is muted too";

/// Chrome, которым представляемся. От него строятся и User-Agent, и `sec-ch-ua`.
const CHROME_MAJOR: u32 = 159;
const ORIGIN: &str = "https://chat.deepseek.com";
const REFERER: &str = "https://chat.deepseek.com/";

/// Откуда страница шлёт запрос: от этого зависит `sec-fetch-site`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchSite {
    /// `/api/` самого chat.deepseek.com.
    SameOrigin,
    /// Другой поддомен deepseek.com (`hif-*`): тот же сайт, другой origin.
    SameSite,
}

/// Заголовки, которые Chrome ставит сам к `fetch` со страницы чата. Без них
/// UA Chrome противоречит остальному запросу.
pub(super) fn insert_browser(headers: &mut HeaderMap, site: FetchSite) {
    let user_agent = format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{CHROME_MAJOR}.0.0.0 Safari/537.36"
    );
    let fixed = [
        ("accept", "*/*"),
        ("accept-encoding", "gzip, deflate, br, zstd"),
        ("accept-language", "en-US,en;q=0.9"),
        ("origin", ORIGIN),
        ("referer", REFERER),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-platform", "\"Windows\""),
        ("sec-fetch-dest", "empty"),
        ("sec-fetch-mode", "cors"),
        ("priority", "u=1, i"),
    ];
    for (name, value) in fixed {
        headers.insert(name, HeaderValue::from_static(value));
    }
    let site = match site {
        FetchSite::SameOrigin => "same-origin",
        FetchSite::SameSite => "same-site",
    };
    headers.insert("sec-fetch-site", HeaderValue::from_static(site));
    if let Ok(value) = HeaderValue::from_str(&user_agent) {
        headers.insert("user-agent", value);
    }
    if let Ok(value) = HeaderValue::from_str(&sec_ch_ua(CHROME_MAJOR)) {
        headers.insert("sec-ch-ua", value);
    }
}

/// Внутри чата сайт шлёт `Referer` его страницы, а не корня.
pub(super) fn insert_session_referer(headers: &mut HeaderMap, session_id: &str) {
    if let Ok(value) = HeaderValue::from_str(&format!("{ORIGIN}/a/chat/s/{session_id}")) {
        headers.insert("referer", value);
    }
}

/// Значения `x-client-*`: сайт шлёт их и на `hif`, но без устройства и токена.
pub(super) fn identity_only(headers: &HeaderMap) -> HeaderMap {
    headers
        .iter()
        .filter(|(name, _)| name.as_str().starts_with("x-client-"))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Список брендов Chrome с подставным брендом, как его строит сам Chromium
/// (`GetGreasedUserAgentBrandVersion`): символы, версия и порядок зависят от мажорной версии.
fn sec_ch_ua(major: u32) -> String {
    const CHARS: [char; 11] = [' ', '(', ':', '-', '.', '/', ')', ';', '=', '?', '_'];
    const VERSIONS: [&str; 3] = ["8", "99", "24"];
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let seed = major as usize;
    let grease = format!(
        "\"Not{}A{}Brand\";v=\"{}\"",
        CHARS[seed % CHARS.len()],
        CHARS[(seed + 1) % CHARS.len()],
        VERSIONS[seed % VERSIONS.len()]
    );
    let order = ORDERS[seed % ORDERS.len()];
    let mut brands = [String::new(), String::new(), String::new()];
    brands[order[0]] = grease;
    brands[order[1]] = format!("\"Chromium\";v=\"{major}\"");
    brands[order[2]] = format!("\"Google Chrome\";v=\"{major}\"");
    brands.join(", ")
}

/// Версия для заголовка: из `[provider] client_version`, иначе встроенная.
/// Негодное значение не валит провайдера: иначе приложение уходит на экран
/// токена с ложной причиной, а встроенная версия хотя бы честно попробует.
pub(super) fn client_version(configured: Option<&str>) -> HeaderValue {
    let default = HeaderValue::from_static(DEFAULT_CLIENT_VERSION);
    let Some(version) = configured.map(str::trim).filter(|v| !v.is_empty()) else {
        return default;
    };
    HeaderValue::from_str(version).unwrap_or_else(|_| {
        tracing::warn!(
            "[provider] client_version = {version:?} is not a valid header value; using {DEFAULT_CLIENT_VERSION}"
        );
        default
    })
}

/// Id устройства из `[provider] device_id`. Сайт принимает только UUID v4;
/// чужая форма не уходит в заголовок, чтобы не выглядеть подделкой.
pub(super) fn device_id(configured: Option<&str>) -> Option<HeaderValue> {
    let id = configured.map(str::trim).filter(|v| !v.is_empty())?;
    let uuid_v4 = regex::Regex::new(
        r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$",
    )
    .expect("uuid pattern");
    if !uuid_v4.is_match(id) {
        tracing::warn!("[provider] device_id is not a UUID v4; not sending it");
        return None;
    }
    HeaderValue::from_str(id).ok()
}

/// Заголовки клиента, которыми представляется веб DeepSeek. С 2.10 веб шлёт
/// устройство с каждым запросом к `/api/`, а `x-device-model` у него пустой.
pub(super) fn insert_identity(
    headers: &mut HeaderMap,
    version: &HeaderValue,
    device: Option<&HeaderValue>,
) {
    headers.insert("x-client-platform", HeaderValue::from_static(PLATFORM));
    headers.insert("x-client-version", version.clone());
    headers.insert("x-client-bundle-id", HeaderValue::from_static(BUNDLE_ID));
    headers.insert("x-client-locale", HeaderValue::from_static(LOCALE));
    let offset = chrono::Local::now().offset().local_minus_utc();
    headers.insert("x-client-timezone-offset", HeaderValue::from(offset));
    if let Some(device) = device {
        headers.insert("x-device-id", device.clone());
        headers.insert("x-device-model", HeaderValue::from_static(""));
    }
}

/// Что делать пользователю при известном коде отказа. Сырой `40005` ничего
/// не говорит тому, кто просто хотел задать вопрос.
pub(super) fn refusal_hint(code: i64) -> Option<&'static str> {
    match code {
        CLIENT_VERSION_TOO_LOW => Some(
            "DeepSeek raised the minimum client version. Run /update; if that doesn't help, set client_version under [provider] in config.toml to the x-client-version chat.deepseek.com sends (DevTools → Network)",
        ),
        INVALID_TOKEN => Some(
            "the token is invalid or expired. Log in at chat.deepseek.com again, then /logout and paste the fresh userToken; also set device_id under [provider] to deepseek-device-id:chat from the same browser's Local Storage, or DeepSeek signs the session out",
        ),
        _ => None,
    }
}

/// Сообщение отказа с подсказкой, если код знакомый.
pub(super) fn with_hint(message: String, code: Option<i64>) -> String {
    match code.and_then(refusal_hint) {
        Some(hint) => format!("{message} — {hint}"),
        None => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Пустое или пробельное значение в конфиге — это «не задано», а не
    /// пустой заголовок, который сервер примет за версию 0.
    #[test]
    fn a_blank_override_falls_back_to_the_built_in_version() {
        assert_eq!(client_version(None), DEFAULT_CLIENT_VERSION);
        assert_eq!(client_version(Some("  ")), DEFAULT_CLIENT_VERSION);
        assert_eq!(client_version(Some(" 2.6.1 ")), "2.6.1");
    }

    #[test]
    fn an_unusable_override_falls_back_instead_of_breaking_the_provider() {
        assert_eq!(client_version(Some("2.6\n.0")), DEFAULT_CLIENT_VERSION);
    }

    /// Строки, снятые с настоящего Chrome этих версий.
    #[test]
    fn brand_list_matches_what_chrome_sends() {
        let real = [
            (
                120,
                r#""Not_A Brand";v="8", "Chromium";v="120", "Google Chrome";v="120""#,
            ),
            (
                123,
                r#""Google Chrome";v="123", "Not:A-Brand";v="8", "Chromium";v="123""#,
            ),
            (
                124,
                r#""Chromium";v="124", "Google Chrome";v="124", "Not-A.Brand";v="99""#,
            ),
            (
                131,
                r#""Google Chrome";v="131", "Chromium";v="131", "Not_A Brand";v="24""#,
            ),
            (
                138,
                r#""Not)A;Brand";v="8", "Chromium";v="138", "Google Chrome";v="138""#,
            ),
            // Снято с chat.deepseek.com 2026-12-16.
            (
                159,
                r#""Google Chrome";v="159", "Not/A)Brand";v="8", "Chromium";v="159""#,
            ),
        ];
        for (major, expected) in real {
            assert_eq!(sec_ch_ua(major), expected, "Chrome {major}");
        }
    }

    #[test]
    fn user_agent_and_client_hints_name_the_same_chrome() {
        let mut headers = HeaderMap::new();
        insert_browser(&mut headers, FetchSite::SameOrigin);
        let major = format!("Chrome/{CHROME_MAJOR}.0.0.0");
        assert!(headers["user-agent"].to_str().unwrap().contains(&major));
        let hint = format!("\"Google Chrome\";v=\"{CHROME_MAJOR}\"");
        assert!(headers["sec-ch-ua"].to_str().unwrap().contains(&hint));
        assert_eq!(headers["sec-fetch-site"], "same-origin");
        insert_browser(&mut headers, FetchSite::SameSite);
        assert_eq!(headers["sec-fetch-site"], "same-site");
    }

    #[test]
    fn inside_a_chat_the_referer_is_the_chat_page() {
        let mut headers = HeaderMap::new();
        insert_browser(&mut headers, FetchSite::SameOrigin);
        insert_session_referer(&mut headers, "11111111-2222-3333-4444-555555555555");
        assert_eq!(
            headers["referer"],
            "https://chat.deepseek.com/a/chat/s/11111111-2222-3333-4444-555555555555"
        );
    }

    /// Сайт шлёт на `hif` только `x-client-*`: без устройства, токена и cookie.
    #[test]
    fn hif_gets_the_client_identity_only() {
        let mut headers = HeaderMap::new();
        let version = HeaderValue::from_static("2.10.2");
        let device = HeaderValue::from_static("0f8fad5b-d9cb-469f-a165-70867728950e");
        insert_identity(&mut headers, &version, Some(&device));
        headers.insert("authorization", HeaderValue::from_static("Bearer t"));
        let identity = identity_only(&headers);
        let mut names: Vec<&str> = identity.keys().map(|name| name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "x-client-bundle-id",
                "x-client-locale",
                "x-client-platform",
                "x-client-timezone-offset",
                "x-client-version"
            ]
        );
    }

    #[test]
    fn known_codes_carry_a_hint_and_unknown_ones_stay_as_is() {
        let version = with_hint("CLIENT_VERSION_TOO_LOW (code 40005)".into(), Some(40005));
        assert!(version.contains("client_version"), "{version}");
        let token = with_hint("invalid token (code 40003)".into(), Some(40003));
        assert!(token.contains("/logout"), "{token}");
        assert_eq!(with_hint("x".into(), Some(40300)), "x");
        assert_eq!(with_hint("x".into(), None), "x");
    }
}
