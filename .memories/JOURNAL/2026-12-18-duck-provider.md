# 2026-12-18 — провайдер Duck.ai

Задача: подключить duck.ai как провайдера, чтобы его модели работали агентами.
Аккаунта нет, ключа нет, cookie нет — но проверки жёсткие.

## Что нашлось в живом сайте

Разведка шла браузером (Playwright) и curl/node с одного IP.

- Чат: `POST https://duck.ai/duckchat/v1/chat`, `Accept: text/event-stream`.
  Тело: `{model, messages, canUseTools, reasoningEffort, …}`. Сообщение —
  `{role, content: [{type:"text",text}]}`; у ассистента текст дублируется в
  `parts`. История присылается клиентом целиком, серверной переписки нет.
- Роль `system` — `400 ERR_BAD_REQUEST` (и строкой, и массивом частей).
  Значит системный промпт уезжает первым сообщением пользователя.
- Ворота: заголовок `X-Vqd-Hash-1`. Без него — `418 ERR_CHALLENGE` с телом
  `cd {cc, gk, i, iadb, o, p, r, s, sc}`; с чужим или протухшим —
  `418 ERR_BN_LIMIT`. curl при этом получал отказ всегда, node — один челлендж,
  потом лимит: проверка смотрит не только на заголовки.
- Скрипт проверки лежит в заголовке `x-vqd-hash-1` **ответа**:
  `GET /duckchat/v1/status` с `x-vqd-accept: 1` (а также в ответах чата —
  цепочка «решение предыдущего ответа»). Это ~4 КБ обфусцированного JS
  («DuckDuckGo Fraud & Abuse»), который заводит свой iframe, меряет DOM и
  `navigator`, а наружу отдаёт `{server_hashes, client_hashes, meta}`.
  Фронтенд исполняет его в скрытом iframe и хеширует каждый `client_hashes`
  через `crypto.subtle` (SHA-256 → base64), дописывая `meta.origin/stack/duration`.
- Токен переиспользуем: один и тот же заголовок принимается на нескольких
  запросах подряд и другим клиентом (node/curl с токеном из браузера — 200).
  Живёт минуты: свежий токен проходил через 53 с и через ~4 минуты, отказ
  приходил позже. Отсюда кэш на процесс с потолком 180 с и кулдауном 60 с.
- Пара `x-fe-version` + `x-fe-signals` от веб-клиента не обязательна, но
  связана: версия без сигналов — отказ, ни одной из них — 200. Мы шлём ни одной.
- Инструменты: при `canUseTools: true` сервер сам выполняет свои инструменты
  (`WebSearch`) и шлёт `{role:"tool-invocation", state:"call"|"result"}`.
  Свои инструменты клиент заявляет заголовком
  `x-duckai-client-tools: {version:1, capabilities:[{name,version,…}]}` —
  это эксперимент `client-tools-support`, по умолчанию выключен; на нём
  родной путь оставлен опциональным (`tools = "native"`).
- Модели: `gpt-6-luna` (по умолчанию), `gpt-6.1-terra`, `gpt-6.2-sol`,
  `gpt-5.6-sol`, `claude-opus-5-5`, `claude-sonnet-5-5`, `claude-haiku-5-5`,
  `mistral-small-2603`, `gpt-oss`. Эндпоинта списка нет — `/models` показывает
  замеченный список.

## Что сделано

- `src/provider/browser.rs` — общий CDP-мост: `Window::open(profile, site)`,
  `evaluate(site, expression)` (с `awaitPromise` и кэшем сессии вкладки),
  `browser_call`, поиск Chrome/Edge. Раньше это было заперто в
  `deepseek/browser.rs` вместе с cookie и входом.
- `src/provider/deepseek/browser.rs` — только site-специфика: WAF-cookie, вход,
  `pick_cookie`, `parse_login`. Поведение прежнее, тесты переехали вместе с
  кодом.
- `src/provider/duck/client.rs` — провод: тело, заголовки, разбор SSE-событий
  (`assistant` → текст, `reasoning` → в ленту не едет, `tool-invocation` →
  вызовы), отказ 418 как «ворота», редирект как отказ.
- `src/provider/duck/jsa.rs` — токен: кэш на процесс, решение в окне браузера,
  кулдаун после провала.
- `src/provider/duck/mod.rs` — `DuckProvider` (`LLMProvider`): маппинг ролей,
  заявка инструментов, повтор на 418 со свежим токеном, `fork`, `list_models`.
- Конфиг: `ProviderProtocol::Duck`, `AccountProvider::Duck`, ветки в
  `build_entry_provider`, `/providers add`, визарде и форме провайдера.

## Чего не проверено

- Окно браузера из приложения: `Window::open` на duck.ai не гонялось (нужен
  запуск TUI). HTTP-путь проверен токеном из браузера.
- Родной канал инструментов (`tools = "native"`): сервер в эксперименте
  отвечал на заявку карточкой `ui-component` вместо вызова — нужен живой прогон.
- Полный `cargo test` не гонялся: сборка тестового бинарника падает нехваткой
  памяти (известный flake, `cargo test -j 1`).

## Падение при первом запуске и фикс

Первый прогон в приложении упал: `the challenge iframe has no document`
(`frame.contentDocument` оказался `null`). Две причины в скрипте решения:

1. `frame.sandbox = 'allow-scripts allow-same-origin'` — у `HTMLIFrameElement`
   `sandbox` только для чтения (`DOMTokenList`), присваивание строки не ставит
   атрибут. Заменено на `setAttribute('sandbox', …)` — как в фронтенде.
2. Документ srcdoc читается одним заходом после `onload`/5 с; добавлено ожидание
   с повторами (20 × 100 мс), пока `contentDocument` не появится.

Фикс проверен живьём на странице duck.ai: решение → токен 1064 символа → чат
`200`.