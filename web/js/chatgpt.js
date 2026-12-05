// Подписка ChatGPT: окно входа (браузер, код устройства, вставка адреса возврата) и строка
// аккаунта с лимитами подписки. Аккаунт один: вход в другой заменяет прежний. Используются
// экранами «Модели» и «Обзор».

import { api, desktop, desktopCall } from './api.js';
import { h, clear, cell, cstate, btn, modal, toast, errorToast, confirmDialog, segmented, input, field, ring, fmt, callout, list } from './ui.js';
import { t } from './i18n.js';
import { store } from './store.js';

/** Аккаунты из последней сводки (обновляется раз в пару секунд). */
export function knownAccounts() {
  return (store.overview && store.overview.chatgpt && store.overview.chatgpt.accounts) || [];
}

/** Перечитать аккаунты сразу, не дожидаясь сводки (после входа или выхода). */
export async function reloadAccounts() {
  const r = await api('/admin/api/chatgpt');
  if (store.overview) store.overview.chatgpt = { accounts: r.accounts, login: r.login };
  return r.accounts;
}

export function accountLabel(a) {
  return a.email || a.id;
}

function openUrl(url) {
  if (desktop) desktopCall('open_url', { url });
  else window.open(url, '_blank', 'noopener');
}

/** «5 ч», «неделя» — длина окна лимита. */
function windowName(minutes) {
  if (!minutes) return t('окно');
  if (minutes === 10080) return t('неделя');
  if (minutes % 1440 === 0) return t('{n} д', { n: minutes / 1440 });
  if (minutes % 60 === 0) return t('{n} ч', { n: minutes / 60 });
  return t('{n} мин', { n: minutes });
}

/** Лимиты подписки одной строкой: «5 ч 23% · неделя 41%, сброс через 2 ч». */
export function limitsText(a) {
  const l = a.limits;
  if (!l) return t('лимиты придут с первым ответом');
  return [l.primary, l.secondary]
    .filter(Boolean)
    .map((w) => {
      const left = w.resets_at ? w.resets_at - Date.now() : null;
      const reset = left != null && left > 0 ? ' · ' + t('сброс через {t}', { t: fmt.ms(left) }) : '';
      return `${windowName(w.window_minutes)} ${fmt.num(w.used_percent)}%${reset}`;
    })
    .join(' · ');
}

/** Самое загруженное окно лимита, 0…1. */
function usedFraction(a) {
  const l = a.limits;
  if (!l) return 0;
  return Math.max(...[l.primary, l.secondary].filter(Boolean).map((w) => w.used_percent / 100), 0);
}

function accountState(a) {
  if (a.needs_login) return cstate(t('нужен вход'), 'bad');
  if (usedFraction(a) >= 1) return cstate(t('лимит исчерпан'), 'bad');
  if (a.usage.last_error && a.usage.errors > a.usage.requests) return cstate(t('ошибки'), 'busy');
  return cstate(a.plan || t('вход выполнен'), 'run');
}

/** Строки аккаунтов: состояние, лимиты, счётчики с запуска, обновление токена и выход. */
export function accountRows(accounts, onChange) {
  return accounts.map((a) => {
    const u = a.usage;
    const refresh = btn(t('Проверить вход'), { inline: true, onClick: async () => {
      try {
        await api(`/admin/api/chatgpt/accounts/${encodeURIComponent(a.id)}/refresh`, { method: 'POST' });
        toast(t('Вход действует'), 'ok');
        onChange && onChange();
      } catch (e) { errorToast(e); }
    } });
    const out = btn(a.needs_login ? t('Убрать') : t('Выйти'), { inline: true, onClick: async () => {
      const busy = (a.upstreams || []).length;
      const text = busy ? t('Апстримы {list} перестанут работать до нового входа.', { list: a.upstreams.join(', ') }) : t('Токены аккаунта будут удалены с этой машины.');
      if (!(await confirmDialog(t('Выйти из {a}?', { a: accountLabel(a) }), text, { ok: t('Выйти'), danger: true }))) return;
      try {
        await api(`/admin/api/chatgpt/accounts/${encodeURIComponent(a.id)}`, { method: 'DELETE' });
        toast(t('Вы вышли из аккаунта'), 'ok');
        onChange && onChange();
      } catch (e) { errorToast(e); }
    } });
    const meta = [
      t('запросов {n}', { n: fmt.num(u.requests) }),
      u.errors ? t('ошибок {n}', { n: fmt.num(u.errors) }) : null,
      u.input_tokens || u.output_tokens ? t('токенов {i} → {o}', { i: fmt.num(u.input_tokens), o: fmt.num(u.output_tokens) }) : null,
      u.last_used_at ? fmt.ago(u.last_used_at) : null,
    ].filter(Boolean).join(' · ');
    return cell({
      label: h('span.jobline',
        h('span.jobline__top', h('strong', accountLabel(a)), accountState(a)),
        h('span.jobline__meta', limitsText(a)),
        h('span.jobline__meta', meta),
        (a.upstreams || []).length ? h('span.jobline__meta', t('апстримы: {list}', { list: a.upstreams.join(', ') })) : null,
        a.needs_login ? h('span.jobline__meta', t('Обновить токен не удалось — войдите заново')) : u.last_error ? h('span.jobline__meta', u.last_error) : null),
      extra: h('span.acct__actions', refresh, out),
    });
  });
}

/**
 * Окно входа в ChatGPT. Через браузер: LMQ открывает страницу входа OpenAI и ждёт возврата на
 * localhost:1455; если браузер на другой машине — адрес возврата вставляют сюда. По коду:
 * код вводят на странице OpenAI с любого устройства. `onDone(label)` — вход выполнен.
 */
export function loginDialog(onDone) {
  let mode = 'browser';
  let view = null;
  let timer = null;
  let closed = false;
  const body = h('div.mform');
  const out = h('div');

  const paste = input('', { placeholder: 'http://localhost:1455/auth/callback?code=…', inputmode: 'url', 'aria-label': t('Адрес из браузера') });
  const pasteRow = field(t('Адрес из браузера'), paste, { hint: t('Если браузер на другой машине: после входа скопируйте адрес из его строки') });
  const pasteBtn = btn(t('Завершить вход'), { inline: true, onClick: async () => {
    try {
      view = await api('/admin/api/chatgpt/login/paste', { method: 'POST', body: { url: paste.value } });
      paint();
      check();
    } catch (e) { errorToast(e); }
  } });

  async function begin() {
    try {
      view = await api('/admin/api/chatgpt/login', { method: 'POST', body: { mode } });
      if (mode === 'browser') openUrl(view.url);
      paint();
      poll();
    } catch (e) { errorToast(e); }
  }

  function poll() {
    clearTimeout(timer);
    timer = setTimeout(check, 1500);
  }

  async function check() {
    if (closed) return;
    try {
      const r = await api('/admin/api/chatgpt');
      view = r.login || view;
    } catch (_) { /* следующая попытка */ }
    paint();
    if (view && view.done) {
      toast(t('Вошли: {a}', { a: view.done }), 'ok');
      onDone && onDone(view.done);
      setTimeout(() => close(), 900);
    } else if (view && view.active) {
      poll();
    }
  }

  function line(kind, text, url) {
    const el = h('div.probe', { role: 'status', 'aria-live': 'polite' });
    if (kind === 'busy') el.append(ring());
    else {
      el.classList.add(kind === 'ok' ? 'probe--ok' : 'probe--error');
      el.append(h('span.probe__dot', { 'aria-hidden': 'true' }));
    }
    el.append(h('span.probe__text', h('span.probe__main', text), url ? h('span.probe__url', url) : null));
    return el;
  }

  function paint() {
    clear(out);
    if (!view || view.kind !== mode) {
      out.append(mode === 'browser'
        ? h('p.group__note', t('Откроется страница входа OpenAI. После входа браузер вернётся на localhost:1455, и LMQ примет его сам'))
        : h('p.group__note', t('Код вводят на странице OpenAI с телефона или другого компьютера. Подходит, когда LMQ работает на сервере')),
        h('div.modal__inline', btn(mode === 'browser' ? t('Открыть страницу входа') : t('Получить код'), { kind: 'filled', inline: true, onClick: begin })));
      return;
    }
    if (view.done) {
      out.append(callout(t('Вошли: {a}', { a: view.done }), 'ok'));
      return;
    }
    if (view.error) {
      out.append(callout(view.error, 'error'), h('div.modal__inline', btn(t('Начать заново'), { inline: true, onClick: begin })));
      return;
    }
    if (mode === 'device') {
      out.append(
        h('p.group__note', t('Откройте страницу и введите код. Код действует 15 минут')),
        h('div.devcode', { 'aria-label': t('Код входа') }, view.user_code || ''),
        line('busy', t('Ждём ввод кода…'), view.url),
        h('div.modal__inline',
          btn(t('Открыть страницу'), { inline: true, onClick: () => openUrl(view.url) }),
          navigator.clipboard ? btn(t('Копировать код'), { inline: true, onClick: () => navigator.clipboard.writeText(view.user_code || '').then(() => toast(t('Скопировано'), 'ok')) }) : null),
      );
      return;
    }
    out.append(
      view.listening
        ? line('busy', t('Ждём вход в браузере…'), t('возврат на localhost:1455'))
        : line('error', t('Порт 1455 занят — после входа вставьте адрес из строки браузера'), null),
      h('div.modal__inline', btn(t('Открыть страницу ещё раз'), { inline: true, onClick: () => openUrl(view.url) })),
      h('div.list', pasteRow),
      h('div.modal__inline', pasteBtn),
    );
  }

  const seg = segmented([{ value: 'browser', label: t('Через браузер') }, { value: 'device', label: t('По коду') }], mode, (v) => {
    mode = v;
    paint();
  });
  const current = knownAccounts()[0];
  body.append(
    h('div.mpick__source', seg),
    callout(t('Только для своих запросов: условия OpenAI не разрешают отвечать подпиской другим людям. Для бота, которым пользуются другие, нужен ключ API'), 'warn'),
    current ? h('p.group__note', t('Вход в другой аккаунт заменит {a}', { a: accountLabel(current) })) : null,
    out,
  );
  const { close } = modal({
    title: t('Вход через ChatGPT'),
    sub: t('Модели подписки станут апстримами LMQ; лимиты — как у Codex'),
    body,
    actions: [{ label: t('Закрыть') }],
    onClose: () => {
      closed = true;
      clearTimeout(timer);
      if (view && view.active && !view.done) api('/admin/api/chatgpt/login', { method: 'DELETE' }).catch(() => {});
    },
  });
  paint();
}

/** Подпись апстрима ChatGPT: на каком аккаунте он работает. */
export function upstreamAccount() {
  const a = knownAccounts()[0];
  return a ? accountLabel(a) : t('нет входа');
}

/** Группа «Подписка ChatGPT» целиком: строка аккаунта и вход или смена аккаунта. */
export function accountsList(accounts, onChange) {
  const login = accounts.length
    ? cell({ label: t('Сменить аккаунт'), onClick: () => loginDialog(onChange) })
    : cell({ label: t('Войти через ChatGPT'), kind: 'tint', onClick: () => loginDialog(onChange) });
  return list(...accountRows(accounts, onChange), login);
}
