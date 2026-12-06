const sectionsEl = document.querySelector('#sections');
const summaryEl = document.querySelector('#summary');
const searchEl = document.querySelector('#search');
const domainEl = document.querySelector('#domain');
const statusEl = document.querySelector('#status');
const pipelineEl = document.querySelector('#include-pipeline');
const tabEls = [...document.querySelectorAll('.tab[data-layer]')];

const state = {
  entries: [],
  sources: [],
  layer: 'all',
  query: '',
  domain: 'all',
  status: 'all',
  includePipeline: false,
};

const escapeHtml = (value) => String(value ?? '').replace(/[&<>"]/g, (char) => ({
  '&': '&amp;',
  '<': '&lt;',
  '>': '&gt;',
  '"': '&quot;',
}[char]));

function entryText(entry) {
  return [
    entry.name,
    entry.title,
    entry.kind,
    entry.domain || 'controls',
    entry.framework,
    entry.status,
    entry.summary,
    ...(entry.triggers || []),
    ...(entry.use_when || []),
    ...(entry.avoid_when || []),
  ].join(' ').toLowerCase();
}

function sourceText(source) {
  return [
    source.id,
    source.name,
    source.scope,
    source.domain,
    source.slot,
    ...(source.kinds || []),
    ...(source.frameworks || []),
    source.status,
    source.license,
    source.summary,
    source.maintenance_note || '',
    ...(source.triggers || []),
    ...(source.use_when || []),
    ...(source.avoid_when || []),
  ].join(' ').toLowerCase();
}

function filteredEntries() {
  return state.entries.filter((entry) => {
    const domain = entry.domain || 'controls';
    const matchesQuery = !state.query || entryText(entry).includes(state.query);
    const matchesDomain = state.domain === 'all' || domain === state.domain;
    const matchesStatus = state.status === 'all' || entry.status === state.status;
    return matchesQuery && matchesDomain && matchesStatus;
  });
}

function filteredSources() {
  return state.sources.filter((source) => {
    if (!state.includePipeline && source.scope === 'asset-pipeline') return false;
    const matchesQuery = !state.query || sourceText(source).includes(state.query);
    const matchesDomain = state.domain === 'all' || source.domain === state.domain;
    const matchesStatus = state.status === 'all' || source.status === state.status;
    return matchesQuery && matchesDomain && matchesStatus;
  });
}

function badge(value, extra = '') {
  return `<span class="badge ${extra} badge-${escapeHtml(value)}">${escapeHtml(value)}</span>`;
}

function list(items, className) {
  if (!items?.length) return '';
  return `<ul class="${className}">${items.map((item) => `<li>${escapeHtml(item)}</li>`).join('')}</ul>`;
}

function entryCard(entry) {
  const previewEntry = entry.previews?.find((item) => item.name === entry.primary_preview)
    || entry.previews?.find((item) => item.name !== 'rest')
    || entry.previews?.[0];
  const preview = previewEntry?.path;
  const install = entry.install?.command || entry.install?.manual || '';
  const base = escapeHtml(entry.path ? `/${entry.path}` : `/entries/${entry.name}`);
  return `
    <article class="card card-entry" data-layer="entries" data-id="${escapeHtml(entry.name)}">
      ${preview ? `<a class="preview" href="${base}/demo/" target="_blank" rel="noreferrer"><img src="/${escapeHtml(preview)}" alt="${escapeHtml(entry.title)} preview" loading="lazy"></a>` : ''}
      <div class="card-body">
        <div class="card-heading">
          <div>
            <h2>${escapeHtml(entry.title)}</h2>
            <p class="name">${escapeHtml(entry.name)}</p>
          </div>
          <div class="badges">${badge(entry.status)}${badge(entry.kind, 'badge-kind')}</div>
        </div>
        <p class="summary">${escapeHtml(entry.summary)}</p>
        <dl class="meta">
          <div><dt>Framework</dt><dd>${escapeHtml(entry.framework)}</dd></div>
          <div><dt>License</dt><dd>${escapeHtml(entry.license)}</dd></div>
          ${entry.customElement ? `<div><dt>Element</dt><dd><code>${escapeHtml(entry.customElement)}</code></dd></div>` : ''}
        </dl>
        <details>
          <summary>适用与禁忌</summary>
          <div class="usage">
            <div><strong>Use when</strong>${list(entry.use_when, 'use-list')}</div>
            <div><strong>Avoid when</strong>${list(entry.avoid_when, 'avoid-list')}</div>
          </div>
        </details>
        <div class="actions">
          <a href="${base}/demo/" target="_blank" rel="noreferrer">Demo</a>
          <a href="${base}/README.md" target="_blank" rel="noreferrer">README</a>
          <a href="${base}/meta.json" target="_blank" rel="noreferrer">meta.json</a>
          ${install ? `<button type="button" data-copy="${escapeHtml(install)}" data-label="复制安装方式">复制安装方式</button>` : ''}
        </div>
      </div>
    </article>`;
}

function sourceCard(source) {
  const isGpl = /\bA?GPL\b/i.test(String(source.license || ''));
  const riskBadges = [
    source.scope === 'asset-pipeline' ? badge('pipeline', 'badge-pipeline') : '',
    isGpl ? badge('GPL', 'badge-danger') : '',
    source.maintenance === 'stale' && source.status !== 'stale' ? badge('stale', 'badge-stale') : '',
  ].filter(Boolean).join('');
  const triggers = (source.triggers || []).slice(0, 6);
  return `
    <article class="card card-source" data-layer="catalog" data-scope="${escapeHtml(source.scope)}" data-id="${escapeHtml(source.id)}">
      <div class="card-body">
        <div class="card-heading">
          <div>
            <h2>${escapeHtml(source.name)}</h2>
            <p class="name">${escapeHtml(source.id)} · ${escapeHtml(source.domain)}/${escapeHtml(source.slot)}</p>
          </div>
          <div class="badges">${badge(source.status)}${riskBadges}</div>
        </div>
        <p class="summary">${escapeHtml(source.summary)}</p>
        ${source.maintenance_note ? `<p class="risk-note">${escapeHtml(source.maintenance_note)}</p>` : ''}
        <dl class="meta">
          <div><dt>Frameworks</dt><dd>${escapeHtml((source.frameworks || []).join(', '))}</dd></div>
          <div><dt>License / Mode</dt><dd>${escapeHtml(source.license)} · ${escapeHtml(source.install_mode)}</dd></div>
          <div class="meta-wide"><dt>Install</dt><dd><code>${escapeHtml(source.install_hint)}</code>${source.install_note ? `<div class="install-note">${escapeHtml(source.install_note)}</div>` : ''}</dd></div>
        </dl>
        ${triggers.length ? `<div class="triggers">${triggers.map((t) => `<span class="chip">${escapeHtml(t)}</span>`).join('')}</div>` : ''}
        <details>
          <summary>适用与禁忌</summary>
          <div class="usage">
            <div><strong>Use when</strong>${list(source.use_when, 'use-list')}</div>
            <div><strong>Avoid when</strong>${list(source.avoid_when, 'avoid-list')}</div>
          </div>
        </details>
        <div class="actions">
          <a href="${escapeHtml(source.url)}" target="_blank" rel="noreferrer">仓库链接</a>
          <button type="button" data-copy="${escapeHtml(source.install_hint)}" data-label="复制安装命令">复制安装命令</button>
          <button type="button" data-copy="${escapeHtml(source.url)}" data-label="复制链接">复制链接</button>
        </div>
      </div>
    </article>`;
}

function renderSection(title, subtitle, cardsHtml, emptyText) {
  return `
    <section class="layer-section">
      <div class="section-header">
        <h3>${escapeHtml(title)}</h3>
        <span class="section-sub">${escapeHtml(subtitle)}</span>
      </div>
      <div class="grid">
        ${cardsHtml || `<p class="empty">${escapeHtml(emptyText)}</p>`}
      </div>
    </section>`;
}

function render() {
  const entries = filteredEntries();
  const sources = filteredSources();
  const runtimeTotal = state.sources.filter((s) => s.scope === 'frontend-runtime').length;
  const pipelineTotal = state.sources.filter((s) => s.scope === 'asset-pipeline').length;
  const visibleCatalogTotal = state.includePipeline ? state.sources.length : runtimeTotal;

  const showEntries = state.layer === 'all' || state.layer === 'entries';
  const showCatalog = state.layer === 'all' || state.layer === 'catalog';

  summaryEl.innerHTML = `
    <strong>entries ${showEntries ? entries.length : 0}</strong> / ${state.entries.length}
    <strong>catalog ${showCatalog ? sources.length : 0}</strong> / ${visibleCatalogTotal}
    <span>asset-pipeline ${state.includePipeline ? `已显示 (${pipelineTotal})` : `已隐藏 (${pipelineTotal})`}</span>`;

  const blocks = [];
  if (showEntries) {
    blocks.push(renderSection(
      '本地可运行控件 (entries)',
      `${entries.length} 项`,
      entries.map(entryCard).join(''),
      '当前筛选条件下没有匹配的本地控件。',
    ));
  }
  if (showCatalog) {
    blocks.push(renderSection(
      '外部资源库 (catalog)',
      `${sources.length} 项${state.includePipeline ? ' · 含 asset-pipeline' : ' · frontend-runtime'}`,
      sources.map(sourceCard).join(''),
      '当前筛选条件下没有匹配的外部资源。',
    ));
  }
  sectionsEl.innerHTML = blocks.join('');
}

async function load() {
  const response = await fetch('/index.json', { cache: 'no-store' });
  const data = await response.json();
  state.entries = data.entries || [];
  state.sources = data.sources || [];
  const domains = [...new Set([
    ...state.entries.map((entry) => entry.domain || 'controls'),
    ...state.sources.map((source) => source.domain),
  ])].sort();
  domainEl.innerHTML = '<option value="all">全部域</option>'
    + domains.map((domain) => `<option value="${escapeHtml(domain)}">${escapeHtml(domain)}</option>`).join('');
  render();
}

for (const tab of tabEls) {
  tab.addEventListener('click', () => {
    state.layer = tab.dataset.layer;
    for (const el of tabEls) {
      const active = el === tab;
      el.classList.toggle('is-active', active);
      el.setAttribute('aria-pressed', String(active));
    }
    render();
  });
}

searchEl.addEventListener('input', () => {
  state.query = searchEl.value.trim().toLowerCase();
  render();
});
domainEl.addEventListener('change', () => {
  state.domain = domainEl.value;
  render();
});
statusEl.addEventListener('change', () => {
  state.status = statusEl.value;
  render();
});
pipelineEl.addEventListener('change', () => {
  state.includePipeline = pipelineEl.checked;
  render();
});

sectionsEl.addEventListener('click', async (event) => {
  const button = event.target.closest('[data-copy]');
  if (!button) return;
  const text = button.dataset.copy;
  const defaultLabel = button.dataset.label || '复制';
  const token = (button.copyToken = (button.copyToken || 0) + 1);
  try {
    await navigator.clipboard.writeText(text);
    button.textContent = '已复制';
  } catch {
    button.textContent = text;
  }
  setTimeout(() => { if (button.copyToken === token) button.textContent = defaultLabel; }, 1400);
});

load().catch((error) => {
  summaryEl.textContent = `index.json 加载失败：${error.message}`;
});
