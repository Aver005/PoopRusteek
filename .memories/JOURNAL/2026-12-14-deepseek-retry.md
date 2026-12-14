# 2026-12-14 — DeepSeek: повтор после лимита и `biz_code 26`

## Находка

В живых прогонах дня 5 из 31 падали `Chat completion refused: invalid message id
(biz_code 26)`. Трасса каждый раз одна: `completion.request parent_message_id=2`
→ `completion.stream.parent` → `completion.stream.provider_error` (лимит, текста
нет) → `completion.stream.rate_limit_retry` → `completion.request
parent_message_id=4` → отказ.

Причина: `read_reply` на событии `parent` сразу зовёт
`mark_session_after_success` — так задумано, чтобы обрыв потока не терял ветку.
Отметка ставит родителем id нового (потом отклонённого) ответа и помечает
системный промпт доставленным. Ветка `retryable` в обработке ошибки потока
отметку не делала, но событие `parent` приходит первым в каждом потоке, так что
она уже была сделана.

## Исправление

- `session.rs`: `RetryPoint`, `retry_point(session_id)` и `rewind_to(point)` —
  родитель, `system_sent_for_session`, `held_system_prompt`,
  `pending_system_prompt`; чужую сессию откат не трогает.
- `stream_completion_once`: снимок сразу после `send_request`, на
  `AppError::RateLimited` откат и запись `completion.*.rewound`.
- Лимит при дописывании ответа (`send_continue`) превращается в
  `AppError::Provider`: текст уже показан, повтор всего запроса задвоил бы его.

## Проверки

- 2275 тестов, clippy и fmt чисто; два новых теста состояния сессии.
- Живая проверка не состоялась: все 16 прогонов упали на создании сессии с
  `INVALID_TOKEN (code 40003)` — токен из `.dev/harness-config.toml` истёк.
  Что проверить с новым токеном: в трассах с `rate_limit_retry` есть
  `rewound`, следующий `completion.request` идёт с прежним родителем, и
  `biz_code 26` нет.
- Подменить адрес DeepSeek в клиенте нельзя (`COMPLETION_URL` задан жёстко),
  поэтому путь потока тестом на заглушке не покрыт.

## Вечер: токены гаснут, аккаунт заблокирован

- Три токена подряд DeepSeek отозвал вместе со входом в браузере после первых
  запросов нашего клиента. Код сайта (main.js, клиент `2.10.2`): каждый запрос к
  `/api/` несёт `x-device-id` (UUID из `localStorage` `deepseek-device-id:chat`) и
  пустой `x-device-model`; при входе — `auth_token/check_device`; есть
  `x-client-timezone-offset`, `x-hif-leim`/`x-hif-dliq` (GET без токена,
  `hif-*.deepseek.com/query`), AWS WAF, `smidV2`.
- В 18:29 аккаунт владельца заблокирован на сутки: «Due to violation of user
  policies». Совпало с пробой сразу после нового входа, на фоне ~70 живых
  прогонов за день.
- Вариант А (устройство, версия 2.10.2, пояс, `hif`) написан и покрыт тестами,
  живьём НЕ проверен. Живые прогоны на аккаунте владельца остановлены.
