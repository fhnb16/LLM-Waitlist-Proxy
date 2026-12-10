import { api } from '../api.js';
import { lineChart, barChart, sparkline } from '../charts.js';
import { h, clear, hero, group, list, cell, field, input, combo, numberInput, select, textarea, cellSwitch, pick, btn, cstate, fmt, modal, toast, errorToast, confirmDialog, state, callout, clone, navBtn, segmented, ring, debounce } from '../ui.js';
import { t, tn } from '../i18n.js';
import { store, on, saveSettings, isLocked } from '../store.js';
import { netOptions, ifaceOptions, proxyOptions } from './settings.js';
import { loginDialog, knownAccounts, accountLabel, accountsList, upstreamAccount, reloadAccounts } from '../chatgpt.js';

/** Аккаунт ChatGPT, которым отвечают апстримы подписки (он в LMQ один). */
function accountCell() {
  const a = knownAccounts()[0];
  return cell({ label: t('Аккаунт'), value: a ? accountLabel(a) + (a.plan ? ' · ' + a.plan : '') : t('нет входа') });
}

/** Условия Sign in with ChatGPT: подписка — только для запросов её владельца. */
const personalOnly = () => callout(t('Только для своих запросов: условия OpenAI не разрешают отвечать подпиской другим людям. Для бота, которым пользуются другие, нужен ключ API'), 'warn');

/** Адреса популярных OpenAI-совместимых серверов для списка «Адрес». Хвост
 *  `/chat/completions` LMQ допишет сам. */
const ENDPOINTS = [
  { value: 'http://127.0.0.1:8080/v1', hint: 'llama.cpp' },
  { value: 'http://127.0.0.1:11434/v1', hint: 'Ollama' },
  { value: 'http://127.0.0.1:8000/v1', hint: 'vLLM' },
  { value: 'http://127.0.0.1:1234/v1', hint: 'LM Studio' },
  { value: 'http://127.0.0.1:5001/v1', hint: 'KoboldCpp' },
  { value: 'https://api.groq.com/openai/v1', hint: 'Groq' },
  { value: 'https://api.openai.com/v1', hint: 'OpenAI' },
  { value: 'https://openrouter.ai/api/v1', hint: 'OpenRouter' },
];

/** `…/v1` → `…/v1/chat/completions`, голый хост → `…/v1/chat/completions`.
 *  То же делает сервер (`routing::chat_url`); здесь — чтобы в настройках лежал полный адрес. */
export function chatUrl(raw) {
  // 0.0.0.0 — адрес прослушивания (так пишет llama-server), подключаться надо к 127.0.0.1.
  let s = String(raw || '').trim().replace(/\/+$/, '').replace(/^(https?:\/\/)0\.0\.0\.0(?=[:/]|$)/i, '$1127.0.0.1').replace(/^(https?:\/\/)\[::\](?=[:/]|$)/i, '$1[::1]');
  if (!s || s.endsWith('/chat/completions')) return s;
  s = s.replace(/\/models$/, '');
  try {
    return new URL(s).pathname.replace(/\//g, '') === '' ? s + '/v1/chat/completions' : s + '/chat/completions';
  } catch (_) {
    return s;
  }
}

/** Проверка ещё не сохранённого апстрима: полный адрес, список моделей, вердикт. */
function probe(body) {
  return api('/admin/api/upstreams/probe', { method: 'POST', body });
}

/** Строка состояния проверки адреса: точка, итог и адрес, на который пойдут запросы. */
function probeLine(el, r) {
  clear(el);
  el.className = 'probe';
  if (r === 'busy') {
    el.append(ring(), h('span.probe__text', t('Проверяем адрес…')));
    return;
  }
  if (!r) return;
  el.classList.add(r.ok ? 'probe--ok' : 'probe--error');
  const main = r.ok
    ? (r.models.length ? t('Отвечает') + ' · ' + tn(r.models.length, 'модель', 'модели', 'моделей') : t('Отвечает, список моделей пуст')) + (r.latency_ms != null ? ' · ' + fmt.ms(r.latency_ms) : '')
    : t(r.error) + (r.detail ? ' · ' + r.detail : '');
  el.append(h('span.probe__dot', { 'aria-hidden': 'true' }), h('span.probe__text', h('span.probe__main', main), r.url ? h('span.probe__url', 'POST ' + r.url) : null));
}

const BREAKER = { closed: ['в работе', 'run'], open: ['исключён', 'bad'], half_open: ['проверка', 'busy'] };

export async function render(ctx) {
  if (ctx.parts[1]) return renderModel(ctx, ctx.parts[1]);
  ctx.title(t('Модели'));
  const root = ctx.root;
  const locked = isLocked('models');
  ctx.actions(locked ? null : navBtn(t('Добавить'), () => addModel(ctx), 'plus'));
  const box = h('div');
  const accts = h('div');
  root.append(hero(t('Модели'), t('Таблица маршрутизации: модель → апстримы со слотами.')), box, accts);
  if (locked) root.prepend(h('div.banner.banner--warn', h('span.banner__title', t('Модели заданы в MODELS_CONFIG')), t('Таблица читается из внешнего файла; правки в панели не действуют.')));
  let sparks = {};
  async function loadStats() {
    try {
      const s = await api('/admin/api/stats?range=1h&group=model');
      if (!ctx.alive()) return;
      sparks = Object.fromEntries(s.groups.map((g) => [g.key, g.points.map((p) => p.jobs)]));
      paint();
    } catch (_) { /* без спарклайнов */ }
  }

  const paint = () => {
    const file = store.settings.file;
    const ov = store.overview;
    const names = Object.keys(file.models);
    clear(box);
    if (!names.length) {
      box.append(state(t('Моделей нет'), t('Добавьте модель: имя, которое бот укажет в поле model, и адрес OpenAI-совместимого сервера.'), btn(t('Добавить модель'), { kind: 'filled', inline: true, onClick: () => addModel(ctx) })));
      return;
    }
    box.append(list(...names.map((name) => {
      const m = file.models[name];
      const rt = ov && ov.models.find((x) => x.name === name);
      const status = !m.enabled ? cstate(t('выключена'), 'off') : rt && !rt.available ? cstate(t('недоступна'), 'bad') : rt && rt.running ? cstate(t('работает'), 'run') : cstate(t('ждёт'), '');
      const aliases = Object.entries(file.aliases || {}).filter(([, v]) => v === name).map(([k]) => k);
      return cell({
        label: h('span.jobline',
          h('span.jobline__top', h('strong', name), status),
          h('span.jobline__meta',
            h('span', t('апстримов: {n}', { n: m.upstreams.length })),
            rt ? h('span', t('слотов: {n}', { n: rt.slots })) : null,
            rt ? h('span', t('очередь: {n}', { n: rt.queued })) : null,
            aliases.length ? h('span', t('алиасы: {a}', { a: aliases.join(', ') })) : null,
            m.fallback.length ? h('span', t('резерв: {a}', { a: m.fallback.join(' → ') })) : null),
          m.description ? h('span.jobline__meta', m.description) : null),
        extra: sparks[name] ? sparkline(sparks[name]) : null,
        onClick: () => ctx.go('#/models/' + encodeURIComponent(name)),
      });
    })));
    box.append(h('p.footnote', t('Бот получает этот список через GET /v1/models. Алиасы видны боту как отдельные модели.')));
  };
  /** Подписка ChatGPT: лимиты и счётчики аккаунта. Без входа группы нет — вход из «Добавить». */
  const paintAccounts = () => {
    const list = knownAccounts();
    clear(accts);
    const changed = () => reloadAccounts().then(paintAccounts).catch(() => {});
    if (list.length) accts.append(group(t('Подписка ChatGPT'), accountsList(list, changed), t('Только для своих запросов. Лимиты приходят в заголовках ответов, счётчики — с запуска LMQ')));
  };
  paint();
  paintAccounts();
  ctx.onDestroy(on('tick', paint));
  ctx.onDestroy(on('tick', paintAccounts));
  ctx.onDestroy(on('settings', paint));
  ctx.onDestroy(on('resync', loadStats));
  if (ctx.params.get('new')) addModel(ctx);
  await loadStats();
}

/**
 * «Новая модель»: адрес (можно `…/v1`) и ключ сразу, LMQ проверяет их и подтягивает
 * список моделей апстрима. Отмеченные модели становятся моделями LMQ: одна — под
 * своим именем, несколько — под именами апстрима.
 */
function addModel(ctx) {
  const engines = store.settings.file.engines || [];
  const existing = store.settings.file.models;
  let source = 'url';
  let found = [];
  let chosen = [];
  let result = null;
  let nameTouched = false;
  let slotsValue = 1;
  let seq = 0;

  const url = combo('', ENDPOINTS, { placeholder: 'https://api.groq.com/openai/v1', inputmode: 'url', label: t('Адрес'), onChange: scheduleProbe });
  const key = input('', { type: 'password', placeholder: t('не нужен для локальных'), autocomplete: 'new-password', 'aria-label': t('Ключ') });
  const iface = combo('', ifaceOptions({}, true), { placeholder: t('как в «Сеть и маршруты»'), label: t('Интерфейс'), onChange: scheduleProbe });
  const proxy = combo('', proxyOptions({}, true), { placeholder: t('как в «Сеть и маршруты»'), label: t('Прокси'), onChange: scheduleProbe });
  netOptions().then((n) => {
    iface.setOptions(ifaceOptions(n, true));
    proxy.setOptions(proxyOptions(n, true));
  });
  const route = () => ({ interface: iface.input.value.trim(), proxy: proxy.input.value.trim() });
  const engine = select(engines.map((e) => ({ value: e.id, label: e.name || e.id })), engines[0] ? engines[0].id : '');
  let accountRow = accountCell();
  const loginRow = cell({ label: t('Войти через ChatGPT'), kind: 'tint', onClick: () => loginDialog(() => reloadAccounts().catch(() => {}).then(() => { paintSource(); run(); })) });
  const chatgptNote = personalOnly();
  const status = h('div.probe', { role: 'status', 'aria-live': 'polite' });
  const name = input('', { placeholder: 'qwen3-27b' });
  const slots = numberInput(1, { min: 1, max: 256, presets: [1, 2, 4, 8, 16], label: t('Слоты'), onChange: (v) => { slotsValue = v; } });
  const filter = input('', { type: 'search', placeholder: t('Найти'), 'aria-label': t('Найти модель') });
  const rows = h('div.mpick__list', { role: 'group', 'aria-label': t('Модели апстрима') });
  const count = h('span.mpick__count');
  const pickBox = h('section.mpick', { hidden: true }, h('div.mpick__head', h('span.mpick__title', t('Модели апстрима')), count), filter, rows);
  const nameRow = field(t('Имя в LMQ'), name, { hint: t('Его бот укажет в поле model') });
  const manyNote = h('p.group__note', { hidden: true });

  const urlRow = field(t('Адрес'), url, { hint: t('Можно вставить …/v1 — LMQ допишет /chat/completions') });
  const keyRow = field(t('Ключ'), key, { hint: t('Проверяется сразу и сохраняется зашифрованным') });
  const ifaceRow = field(t('Интерфейс'), iface, { hint: t('Ethernet, happ-tun, IP или system') });
  const proxyRow = field(t('Прокси'), proxy, { hint: t('socks5://127.0.0.1:10808, http://… или none') });
  const engineRow = field(t('Движок'), engine, { hint: t('Адрес и слоты возьмутся из движка') });
  const slotsRow = field(t('Слоты'), slots, { hint: t('Одновременных запросов (--parallel у llama.cpp)') });

  const sources = [{ value: 'url', label: t('По адресу') }];
  if (engines.length) sources.push({ value: 'engine', label: t('Локальный движок') });
  sources.push({ value: 'chatgpt', label: t('Подписка ChatGPT') });
  const sourceSwitch = h('div.mpick__source', segmented(sources, source, (v) => {
    source = v;
    paintSource();
    run();
  }));

  function paintSource() {
    const chatgpt = source === 'chatgpt';
    const signedIn = knownAccounts().length > 0;
    urlRow.hidden = keyRow.hidden = source !== 'url';
    ifaceRow.hidden = proxyRow.hidden = source === 'engine';
    engineRow.hidden = source !== 'engine';
    const fresh = accountCell();
    accountRow.replaceWith(fresh);
    accountRow = fresh;
    accountRow.hidden = !chatgpt || !signedIn;
    loginRow.hidden = !chatgpt || signedIn;
    chatgptNote.hidden = !chatgpt;
    slotsRow.querySelector('.field__hint').textContent = source === 'engine'
      ? t('1 — взять --parallel из движка')
      : chatgpt ? t('Одновременных запросов к подписке') : t('Одновременных запросов (--parallel у llama.cpp)');
  }

  /** Проверка: последний ответ побеждает, устаревшие отбрасываются. */
  async function run() {
    const my = ++seq;
    result = null;
    if ((source === 'url' && !url.input.value.trim()) || (source === 'chatgpt' && !knownAccounts().length)) {
      probeLine(status, null);
      setFound([]);
      return;
    }
    const body = source === 'engine'
      ? { engine: engine.value }
      : source === 'chatgpt'
        ? { provider: 'chatgpt', ...route() }
        : { url: url.input.value, api_key: key.value, ...route() };
    probeLine(status, 'busy');
    let r;
    try {
      r = await probe(body);
    } catch (e) {
      r = { ok: false, url: '', models: [], error: e.message };
    }
    if (my !== seq) return;
    result = r;
    probeLine(status, r);
    setFound(r.ok ? r.models : []);
    if (r.need_key && source === 'url' && !key.value) key.focus();
  }
  const later = debounce(run, 500);
  function scheduleProbe() {
    ++seq;
    result = null;
    probeLine(status, null);
    later();
  }
  key.addEventListener('input', scheduleProbe);
  engine.addEventListener('change', run);

  function setFound(ids) {
    found = ids;
    chosen = chosen.filter((x) => found.includes(x));
    // Один вариант — сразу отмечен: обычно это локальный сервер с одной моделью.
    if (found.length === 1 && !chosen.length) chosen = [found[0]];
    pickBox.hidden = !found.length;
    filter.hidden = found.length <= 8;
    paintRows();
    syncName();
  }

  function paintRows() {
    const q = filter.value.trim().toLowerCase();
    clear(rows);
    const shown = found.filter((id) => !q || id.toLowerCase().includes(q));
    for (const id of shown) {
      const box = h('input.mpick__check', { type: 'checkbox', checked: chosen.includes(id) });
      box.addEventListener('change', () => {
        chosen = box.checked ? [...chosen, id] : chosen.filter((x) => x !== id);
        paintCount();
        syncName();
      });
      rows.append(h('label.mpick__item', box, h('span.mpick__id', id), existing[id] ? h('span.mpick__note', t('уже есть')) : null));
    }
    if (!shown.length) rows.append(h('p.mpick__empty', t('Ничего не найдено')));
    paintCount();
  }

  function paintCount() {
    count.textContent = chosen.length ? t('выбрано {n} из {m}', { n: chosen.length, m: found.length }) : t('всего {m}', { m: found.length });
  }

  /** Одна модель — имя подставляется из неё, пока человек его не правил; несколько — имена апстрима. */
  function syncName() {
    const many = chosen.length > 1;
    nameRow.hidden = many;
    manyNote.hidden = !many;
    if (many) manyNote.textContent = t('Будут созданы модели с именами апстрима: {list}', { list: chosen.join(', ') });
    if (!nameTouched && chosen.length === 1) name.value = chosen[0];
    createBtn.textContent = many ? t('Создать {n}', { n: chosen.length }) : t('Создать');
  }
  name.addEventListener('input', () => { nameTouched = name.value.trim() !== ''; });
  filter.addEventListener('input', paintRows);

  const upstream = (target) => ({
    name: '',
    provider: source === 'chatgpt' ? 'chatgpt' : 'openai',
    url: source === 'url' ? (result && result.url) || chatUrl(url.input.value) : '',
    model: target,
    api_key: source === 'url' ? key.value.trim() : '',
    slots: slotsValue || 1,
    engine: source === 'engine' ? engine.value : '',
    stream: false, timeout: 0, ...(source !== 'engine' ? route() : { interface: '', proxy: '' }), drop_params: [],
  });

  async function create() {
    // Пары «имя в LMQ → имя у апстрима».
    const plan = chosen.length > 1 ? chosen.map((id) => [id, id]) : [[name.value.trim(), chosen[0] || '']];
    if (!plan[0][0]) throw new Error(t('Введите имя модели'));
    if (source === 'url' && !url.input.value.trim()) throw new Error(t('Укажите адрес'));
    if (source === 'chatgpt' && !chosen.length) throw new Error(t('Отметьте модель подписки'));
    const file = clone(store.settings.file);
    const taken = plan.map(([n]) => n).filter((n) => file.models[n]);
    if (taken.length) throw new Error(t('Модель {n} уже есть', { n: taken.join(', ') }));
    for (const [n, target] of plan) {
      file.models[n] = {
        upstreams: [upstream(target === n ? '' : target)],
        defaults: {}, force: {}, fallback: [], max_queue: null, enabled: true, description: '', vision: false,
      };
    }
    await saveSettings(file);
    if (plan.length === 1) {
      toast(t('Модель {n} создана', { n: plan[0][0] }), 'ok');
      ctx.go('#/models/' + encodeURIComponent(plan[0][0]));
    } else {
      toast(t('Создано моделей: {n}', { n: plan.length }), 'ok');
    }
  }

  const { panel } = modal({
    title: t('Новая модель'),
    sub: t('Вставьте адрес сервера — LMQ проверит его и покажет модели'),
    wide: true,
    body: h('div.mform',
      sourceSwitch,
      h('div.list', urlRow, keyRow, accountRow, loginRow, ifaceRow, proxyRow, engineRow),
      chatgptNote,
      status,
      pickBox,
      h('div.list.mform__lmq', nameRow, slotsRow),
      manyNote),
    actions: [
      { label: t('Отмена') },
      { label: t('Создать'), kind: 'filled', onClick: create },
    ],
  });
  const createBtn = panel.querySelector('.modal__foot .btn--filled');
  paintSource();
}

function jsonArea(value, onValid) {
  const ta = textarea(JSON.stringify(value || {}, null, 2), { rows: 4 });
  const err = h('span.field__hint', { style: { color: 'var(--danger)', gridColumn: '1' } });
  ta.addEventListener('input', () => {
    try {
      const v = ta.value.trim() ? JSON.parse(ta.value) : {};
      if (typeof v !== 'object' || Array.isArray(v) || v === null) throw new Error(t('нужен объект { … }'));
      ta.classList.remove('code--invalid');
      err.textContent = '';
      onValid(v);
    } catch (e) {
      ta.classList.add('code--invalid');
      err.textContent = e.message;
      onValid(undefined);
    }
  });
  return [ta, err];
}

async function renderModel(ctx, name) {
  ctx.back('#/models', t('Модели'));
  ctx.title(name);
  const root = ctx.root;
  if (!store.settings.file.models[name]) {
    root.append(state(t('Модель не найдена'), name));
    return;
  }
  const draft = clone(store.settings.file);
  const m = draft.models[name];
  const mask = store.settings.mask;
  const locked = isLocked('models');
  let invalid = new Set();
  let dirty = false;
  const saveBtn = navBtn(t('Сохранить'), save);
  const touch = () => {
    dirty = true;
    saveBtn.disabled = invalid.size > 0;
  };
  ctx.actions(locked ? null : saveBtn);

  async function save() {
    if (invalid.size) {
      toast(t('Исправьте JSON в параметрах'), 'error');
      return;
    }
    for (const u of m.upstreams) if (u.url && u.provider !== 'chatgpt') u.url = chatUrl(u.url);
    try {
      await saveSettings(draft);
      dirty = false;
      toast(t('Сохранено'), 'ok');
      paintRuntime();
    } catch (e) {
      errorToast(e);
    }
  }

  const others = Object.keys(draft.models).filter((x) => x !== name);
  const aliasInput = input(Object.entries(draft.aliases || {}).filter(([, v]) => v === name).map(([k]) => k).join(', '), { placeholder: 'fast, small' });
  aliasInput.addEventListener('input', () => {
    for (const [k, v] of Object.entries(draft.aliases || {})) if (v === name) delete draft.aliases[k];
    for (const a of aliasInput.value.split(',').map((x) => x.trim()).filter(Boolean)) draft.aliases[a] = name;
    touch();
  });
  const desc = input(m.description, { placeholder: t('например: основная, 27B Q4') });
  desc.addEventListener('input', () => { m.description = desc.value; touch(); });
  const maxQ = numberInput(m.max_queue, { min: 1, nullable: true, placeholder: t('без предела'), presets: [10, 20, 50, 100, 200], label: t('Предел очереди'), onChange: (v) => { m.max_queue = v; touch(); } });

  const runtime = h('div');
  const charts = h('div.plots');
  const ups = h('div');
  const [defArea, defErr] = jsonArea(m.defaults, (v) => { if (v) { m.defaults = v; invalid.delete('d'); } else invalid.add('d'); touch(); });
  const [forceArea, forceErr] = jsonArea(m.force, (v) => { if (v) { m.force = v; invalid.delete('f'); } else invalid.add('f'); touch(); });
  const testOut = h('div');

  root.append(
    hero(name, m.description || t('Модель')),
    runtime,
    group(t('Основное'), list(
      field(t('Описание'), desc),
      cellSwitch(t('Включена'), m.enabled, (v) => { m.enabled = v; touch(); }, { sub: t('Выключенная модель пропадает из /v1/models') }),
      cellSwitch(t('Понимает картинки'), !!m.vision, (v) => { m.vision = v; touch(); }, { sub: t('В /v1/models появится признак vision — бот будет отправлять фото') }),
      field(t('Предел очереди'), maxQ, { hint: t('Сверх — резервная модель или 429') }),
      field(t('Алиасы'), aliasInput, { hint: t('Через запятую. Бот может указать любой из них') }),
    )),
    group(t('Резервные модели'), others.length ? pick(others, m.fallback, (v) => { m.fallback = v; touch(); }) : h('p.group__note', t('Других моделей нет.')),
      t('При ошибке, переполнении или исключённых апстримах задание переходит на следующую модель по порядку выбора. В колбэке приходит фактическая модель.')),
    ups,
    group(t('Параметры по умолчанию'), h('div.list', h('div.field.field--stack', h('span.field__label', 'defaults'), defArea, defErr)), t('Подставляются, если бот их не прислал. Например: {"max_tokens": 400}')),
    group(t('Принудительные параметры'), h('div.list', h('div.field.field--stack', h('span.field__label', 'force'), forceArea, forceErr)), t('Перекрывают присланное. Например: {"chat_template_kwargs": {"enable_thinking": false}}')),
    group(t('Проверка'), list(cell({ label: t('Отправить тестовый запрос'), kind: 'tint', onClick: test })), t('Короткий синхронный запрос «Reply with: OK» с высшим приоритетом.')),
    testOut,
    h('h2.group__title', t('Статистика за час')),
    charts,
    locked ? null : group(null, list(cell({ label: t('Удалить модель'), kind: 'danger', onClick: remove }))),
  );

  /** Параметры, которые апстрим не принимает: через запятую. */
  function dropField(u) {
    const el = input((u.drop_params || []).join(', '), { placeholder: 'mirostat, chat_template_kwargs' });
    el.addEventListener('input', () => { u.drop_params = el.value.split(/[,;\s]+/).map((x) => x.trim()).filter(Boolean); touch(); });
    return field(t('Не отправлять параметры'), el, { hint: t('Через запятую. Отклонённые апстримом параметры LMQ убирает и сам') });
  }

  /** «Имя у апстрима»: список моделей самого апстрима по адресу и ключу из черновика
   *  (сохранять не нужно). `reload` — после правки адреса, ключа или маршрута. */
  function upstreamModelField(u, i) {
    const el = combo(u.model, [], { placeholder: name, label: t('Имя у апстрима'), onChange: (v) => { u.model = v.trim(); touch(); } });
    const hint = h('span.probe', { role: 'status', 'aria-live': 'polite' });
    const asName = { value: '', label: t('как имя модели'), hint: name };
    let seq = 0;
    const reload = async () => {
      const my = ++seq;
      probeLine(hint, 'busy');
      let r;
      try {
        r = await probe({ url: u.url, api_key: u.api_key, engine: u.engine, interface: u.interface, proxy: u.proxy, model: name, index: i, provider: u.provider || 'openai' });
      } catch (e) {
        r = { ok: false, url: '', models: [], error: e.message };
      }
      if (my !== seq) return;
      probeLine(hint, r);
      el.setOptions([asName, ...r.models.map((id) => ({ value: id }))]);
    };
    reload();
    const row = field(t('Имя у апстрима'), el, { hint: t('Что ждёт сервер модели. Пусто — имя модели') });
    row.append(hint);
    return { row, reload: debounce(reload, 600) };
  }

  function paintUpstreams() {
    clear(ups);
    if (m.upstreams.some((u) => u.provider === 'chatgpt')) ups.append(personalOnly());
    const engines = [{ value: '', label: t('нет') }, ...(draft.engines || []).map((e) => ({ value: e.id, label: e.name || e.id }))];
    m.upstreams.forEach((u, i) => {
      const f = (label, key, attrs = {}, hint) => {
        const el = input(u[key], attrs);
        el.addEventListener('input', () => { u[key] = attrs.type === 'number' ? Number(el.value) || 0 : el.value; touch(); });
        return field(label, el, { hint });
      };
      /** Поле со списком вариантов; later(n) — варианты из /admin/api/network. */
      const cf = (label, key, options, attrs = {}, hint, later) => {
        const el = combo(u[key], options, { ...attrs, label, onChange: (v) => { u[key] = v.trim(); touch(); } });
        if (later) netOptions().then((n) => el.setOptions(later(n)));
        return field(label, el, { hint });
      };
      const nf = (label, key, opts, hint) => field(label, numberInput(u[key], { ...opts, label, zero: opts.zero, onChange: (v) => { u[key] = v ?? 0; touch(); } }), { hint });
      const eng = select(engines, u.engine);
      eng.addEventListener('change', () => { u.engine = eng.value; touch(); paintUpstreams(); });
      const target = upstreamModelField(u, i);
      /** Поле, после правки которого список моделей апстрима перечитывается. */
      const watched = (row) => {
        for (const el of row.querySelectorAll('input, select')) for (const ev of ['input', 'change']) el.addEventListener(ev, target.reload);
        return row;
      };
      const prov = select([{ value: 'openai', label: t('OpenAI-совместимый сервер') }, { value: 'chatgpt', label: t('Подписка ChatGPT') }], u.provider || 'openai');
      prov.addEventListener('change', () => {
        u.provider = prov.value;
        if (u.provider === 'chatgpt') u.engine = '';
        touch();
        paintUpstreams();
      });
      const title = t('Апстрим {n}', { n: i + 1 }) + (u.name ? ' · ' + u.name : '');
      const removeRow = m.upstreams.length > 1 ? cell({ label: t('Удалить апстрим'), kind: 'danger', onClick: () => { m.upstreams.splice(i, 1); touch(); paintUpstreams(); } }) : null;
      if (u.provider === 'chatgpt') {
        const signedIn = knownAccounts().length > 0;
        ups.append(group(title, list(
          f(t('Подпись'), 'name', { placeholder: `${name}#${i}` }),
          field(t('Источник'), prov),
          signedIn
            ? accountCell()
            : cell({ label: t('Войти через ChatGPT'), kind: 'tint', onClick: () => loginDialog(() => reloadAccounts().catch(() => {}).then(paintUpstreams)) }),
          target.row,
          nf(t('Слоты'), 'slots', { min: 1, max: 64, presets: [1, 2, 4, 8] }, t('Одновременных запросов к подписке')),
          nf(t('Таймаут, с'), 'timeout', { min: 0, presets: [0, 60, 120, 300, 600], unit: 's', zero: 'UPSTREAM_TIMEOUT' }, null),
          watched(cf(t('Интерфейс'), 'interface', [], { placeholder: t('как в «Сеть и маршруты»') }, t('Ethernet, happ-tun, IP или system'), (n) => ifaceOptions(n, true))),
          watched(cf(t('Прокси'), 'proxy', [], { placeholder: t('как в «Сеть и маршруты»') }, t('socks5://127.0.0.1:10808, http://… или none'), (n) => proxyOptions(n, true))),
          dropField(u),
          removeRow,
        ), t('Подписка не принимает temperature, max_tokens и другие параметры выборки — LMQ их не отправляет. reasoning_effort и картинки работают.')));
        return;
      }
      ups.append(group(title, list(
        f(t('Подпись'), 'name', { placeholder: `${name}#${i}` }),
        field(t('Источник'), prov),
        field(t('Движок'), eng, { hint: u.engine ? t('Адрес и слоты берутся из движка, поля ниже можно оставить пустыми') : null }),
        watched(cf(t('Адрес'), 'url', ENDPOINTS, { placeholder: u.engine ? t('из движка') : 'https://api.groq.com/openai/v1', inputmode: 'url' }, t('Можно вставить …/v1 — LMQ допишет /chat/completions'))),
        watched(f(t('Ключ'), 'api_key', { type: 'password', placeholder: t('не нужен'), autocomplete: 'new-password' }, u.api_key === mask ? t('Сохранён. Введите новый, чтобы заменить') : null)),
        target.row,
        nf(t('Слоты'), 'slots', { min: 1, max: 256, presets: [1, 2, 4, 8, 16] }, u.engine ? t('1 — взять --parallel из движка') : t('Одновременных запросов')),
        nf(t('Таймаут, с'), 'timeout', { min: 0, presets: [0, 30, 60, 120, 300, 600], unit: 's', zero: 'UPSTREAM_TIMEOUT' }, null),
        cellSwitch(t('Стрим к апстриму'), u.stream, (v) => { u.stream = v; touch(); }, { sub: t('Ответ собирается внутри; боту всё равно уходит целиком') }),
        watched(cf(t('Интерфейс'), 'interface', [], { placeholder: t('как в «Сеть и маршруты»') }, t('Ethernet, happ-tun, IP или system'), (n) => ifaceOptions(n, true))),
        watched(cf(t('Прокси'), 'proxy', [], { placeholder: t('как в «Сеть и маршруты»') }, t('socks5://127.0.0.1:10808, http://… или none'), (n) => proxyOptions(n, true))),
        dropField(u),
        removeRow,
      )));
    });
    ups.append(group(null, list(cell({ label: t('Добавить апстрим'), kind: 'tint', onClick: () => { m.upstreams.push({ name: '', provider: 'openai', url: '', model: '', api_key: '', slots: 1, engine: '', stream: false, timeout: 0, interface: '', proxy: '', drop_params: [] }); touch(); paintUpstreams(); } })),
      t('При ошибке соединения или 5xx задание переходит к следующему апстриму; 4xx — ошибка задания.')));
  }

  function paintRuntime() {
    const rt = store.overview && store.overview.models.find((x) => x.name === name);
    clear(runtime);
    if (!rt) return;
    runtime.append(group(t('Сейчас'), list(
      cell({ label: t('Очередь'), value: String(rt.queued) }),
      cell({ label: t('Выполняется'), value: `${rt.running} / ${rt.slots}` }),
      ...rt.upstreams.map((u) => {
        const [label, kind] = BREAKER[u.health.breaker] || [u.health.breaker, ''];
        const extra = h('span', { style: { display: 'inline-flex', gap: '8px', alignItems: 'center' } },
          cstate(t(label), u.usable ? kind : 'bad'),
          u.health.breaker !== 'closed' ? btn(t('Сбросить'), { inline: true, onClick: async () => {
            try {
              await api(`/admin/api/upstreams/${encodeURIComponent(u.id)}/reset`, { method: 'POST' });
              toast(t('Выключатель сброшен'), 'ok');
            } catch (e) { errorToast(e); }
          } }) : null);
        const sub = [
          u.provider === 'chatgpt' ? t('ChatGPT: {a}', { a: upstreamAccount() }) : null,
          `${u.busy}/${u.slots} ${t('слотов')}`,
          u.health.check_latency_ms != null ? t('проверка {v}', { v: fmt.ms(u.health.check_latency_ms) }) : null,
          u.engine ? t('движок {e}: {s}', { e: u.engine, s: u.engine_status || '—' }) : null,
          u.health.last_error ? u.health.last_error : null,
        ].filter(Boolean).join(' · ');
        return cell({ label: h('span.jobline', h('span.jobline__top', h('span.jobline__id', u.id)), h('span.jobline__meta', u.url), h('span.jobline__meta', sub)), extra });
      }),
    )));
  }

  const plots = [];
  async function paintCharts() {
    try {
      const s = await api('/admin/api/stats?range=1h&model=' + encodeURIComponent(name));
      if (!ctx.alive()) return;
      if (plots.length) {
        for (const plot of plots) plot.update({ points: s.points });
        return;
      }
      const a = h('div');
      const b = h('div');
      charts.append(a, b);
      plots.push(
        lineChart(a, { title: t('Время ответа'), points: s.points, series: [{ key: 'lat_p50', label: 'p50', color: 'var(--tint)' }, { key: 'lat_p95', label: 'p95', color: 'var(--warn)', dash: true }], yFormat: fmt.ms }),
        barChart(b, { title: t('Задания'), points: s.points, series: [{ key: 'ok', label: t('успешно'), color: 'var(--ok)' }, { key: 'errors', label: t('ошибки'), color: 'var(--danger)' }] }),
      );
    } catch (_) { /* без графиков */ }
  }

  async function test() {
    clear(testOut).append(h('div.summary__wait', h('span.ring'), t('Ждём ответ…')));
    if (dirty) await save();
    try {
      const r = await api(`/admin/api/models/${encodeURIComponent(name)}/test`, { method: 'POST', body: {} });
      clear(testOut).append(r.ok
        ? callout(t('Ответ за {v}: «{text}»', { v: fmt.ms(r.latency_ms), text: (r.text || '').slice(0, 200) }), 'ok')
        : callout(t('Ошибка ({s}): {e}', { s: r.status || '—', e: r.error }), 'error'));
    } catch (e) {
      clear(testOut).append(callout(e.message, 'error'));
    }
  }

  async function remove() {
    if (!(await confirmDialog(t('Удалить модель {n}?', { n: name }), t('Задания этой модели в очереди завершатся ошибкой. Ссылки на неё из резервов и алиасов будут убраны.'), { ok: t('Удалить'), danger: true }))) return;
    const file = clone(store.settings.file);
    delete file.models[name];
    for (const [k, v] of Object.entries(file.aliases || {})) if (v === name) delete file.aliases[k];
    for (const mm of Object.values(file.models)) mm.fallback = mm.fallback.filter((f) => f !== name);
    try {
      await saveSettings(file);
      toast(t('Модель удалена'), 'ok');
      ctx.go('#/models');
    } catch (e) {
      errorToast(e);
    }
  }

  paintUpstreams();
  paintRuntime();
  paintCharts();
  ctx.onDestroy(on('tick', paintRuntime));
  ctx.onDestroy(on('resync', paintCharts));
  ctx.onDestroy(() => plots.forEach((plot) => plot.destroy()));
  if (locked) {
    for (const el of root.querySelectorAll('input, select, textarea, .switch__input')) el.disabled = true;
    root.prepend(callout(t('Таблица моделей задана в MODELS_CONFIG — здесь только просмотр.'), 'warn'));
  }
}
