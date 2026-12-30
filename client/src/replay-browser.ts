import type { LauncherHostAdapter } from './launcher-core.js';
import type { Locale } from './i18n-locales.js';
import { detectDocumentLocale, formatReplayBytes, formatReplayDuration, replayText } from './replay-i18n.js';

export interface ReplayListing {
  id?:string; round_id?:string | number; path?:string; asset_base?:string; source_base?:string;
  name?:string; map_name?:string;
  world_name?:string; duration_ms?:number; byte_len?:number; size_bytes?:number;
  mobs?:number; players?:number; player_count?:number;
  markers?:unknown[] | number; marker_count?:number;
}

export interface ReplaySourceOption {
  id: string;
  label: string;
  url: string;
  online?: boolean;
}

export interface ReplayBrowserHandle {
  updateSources(sources: ReplaySourceOption[]): void;
  reload(): Promise<void>;
}

const REPLAY_SOURCE_STORAGE_KEY = 'dmrun_replay_source_v1';
const CUSTOM_SOURCE_VALUE = '__custom__';

function readStoredSource(doc: Document): string {
  try {
    return doc.defaultView?.localStorage?.getItem(REPLAY_SOURCE_STORAGE_KEY)?.trim() ?? '';
  } catch {
    return '';
  }
}

function writeStoredSource(doc: Document, value: string): void {
  try {
    const store = doc.defaultView?.localStorage;
    if (!store) return;
    if (value) store.setItem(REPLAY_SOURCE_STORAGE_KEY, value);
    else store.removeItem(REPLAY_SOURCE_STORAGE_KEY);
  } catch {
    /* ignore storage errors */
  }
}

function hostDisplay(url: string): string {
  return url.replace(/^https?:\/\//i, '').replace(/\/+$/, '');
}

export function showArchiveList(root:HTMLElement, adapter:LauncherHostAdapter, records:ReplayListing[], explicitLocale?:Locale) {
  const doc=root.ownerDocument;
  const locale=detectDocumentLocale(doc, explicitLocale);
  const tr=(key:Parameters<typeof replayText>[1], vars?:Record<string, string | number>)=>replayText(locale, key, vars);
  root.replaceChildren();
  if (!records.length) {
    const empty = doc.createElement('p');
    empty.className = 'dm-replay-status-msg';
    empty.textContent = tr('noRecordings');
    root.append(empty);
    return;
  }
  for (const r of records) {
    const b=doc.createElement('button');
    b.className='dm-replay-row';
    if (r.path) b.dataset.path=r.path;
    const id=String(r.id ?? r.round_id ?? '');
    const title=doc.createElement('strong'), meta=doc.createElement('span');
    title.textContent=[r.name || r.world_name || tr('roundFallback',{id}),r.map_name].filter(Boolean).join(' · ');
    const describe=()=>{
      const players=r.player_count ?? r.players;
      const markers=Array.isArray(r.markers)?r.markers.length:r.marker_count ?? r.markers;
      const bytes=r.size_bytes ?? r.byte_len;
      meta.textContent=[
        r.duration_ms!=null && formatReplayDuration(r.duration_ms, locale),
        bytes!=null && formatReplayBytes(bytes),
        players!=null ? tr('players',{n:players}) : r.mobs!=null && tr('mobs',{n:r.mobs}),
        markers!=null && tr('markers',{n:markers}),
      ].filter(Boolean).join('   ·   ') || tr('openArrow');
    };
    describe();
    // The index can be large. Load it only for the focused recording.
    if (adapter.replayDetails && id && r.markers==null && r.marker_count==null) {
      let loading=false;
      b.onfocus=b.onpointerenter=async ()=>{
        if (loading) return;
        loading=true;
        try { Object.assign(r,await adapter.replayDetails!(id, r.source_base));describe(); }
        catch { loading=false; }
      };
    }
    b.append(title,meta);
    b.onclick=()=>{
      const assetsInput = doc.querySelector<HTMLInputElement>('#dm-replay-assets')?.value.trim();
      adapter.openReplay?.(r.path || '/api/replays/'+encodeURIComponent(id)+'/file', assetsInput || r.asset_base);
    };
    const localPath = r.path && !/^https?:/.test(r.path) && !r.path.startsWith('/api/replays/') ? r.path : '';
    if (localPath && adapter.deleteReplay) {
      const wrap = doc.createElement('div');
      wrap.className = 'dm-replay-item';
      const del = doc.createElement('button');
      del.type = 'button';
      del.className = 'dm-replay-del';
      del.textContent = tr('deleteBtn');
      del.title = tr('deleteReplayTitle');
      del.setAttribute('aria-label', tr('deleteReplayTitle'));
      let armed = false;
      let timer: ReturnType<typeof setTimeout> | undefined;
      const reset = () => {
        armed = false;
        del.classList.remove('confirming');
        del.textContent = tr('deleteBtn');
      };
      del.onclick = (e) => {
        e.stopPropagation();
        if (!armed) {
          armed = true;
          del.classList.add('confirming');
          del.textContent = tr('confirmDeleteBtn');
          clearTimeout(timer);
          timer = setTimeout(reset, 4000);
          return;
        }
        clearTimeout(timer);
        adapter.deleteReplay?.(localPath);
      };
      wrap.append(b, del);
      root.append(wrap);
    } else {
      root.append(b);
    }
  }
}

export function replayBrowser(
  root: HTMLElement,
  adapter: LauncherHostAdapter,
  explicitLocale?: Locale,
  initialSources: ReplaySourceOption[] = [],
): ReplayBrowserHandle {
  const doc=root.ownerDocument;
  const locale=detectDocumentLocale(doc, explicitLocale);
  const tr=(key:Parameters<typeof replayText>[1], vars?:Record<string, string | number>)=>replayText(locale, key, vars);
  let sources: ReplaySourceOption[] = [...initialSources];
  let showingHubHint = false;
  let loadSeq = 0;

  const title=doc.createElement('h2'), drop=doc.createElement('button'), file=doc.createElement('input');
  const list=doc.createElement('div'), reload=doc.createElement('button');
  title.textContent=tr('browserTitle');
  file.type='file';file.accept='.dmrec';file.hidden=true;
  drop.className='dm-replay-drop';
  const dropIco=doc.createElement('span');
  dropIco.className='dm-replay-drop-ico';
  dropIco.setAttribute('aria-hidden','true');
  dropIco.innerHTML='<svg viewBox="0 0 24 24" width="28" height="28" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2"/><path d="M7 4v16M17 4v16M3 8h4M3 12h4M3 16h4M17 8h4M17 12h4M17 16h4"/><path d="m10.5 9.5 4.2 2.5-4.2 2.5v-5z" fill="currentColor" stroke="none"/></svg>';
  const dropLabel=doc.createElement('span');
  dropLabel.className='dm-replay-drop-text';
  dropLabel.textContent=tr('dropHint');
  drop.append(dropIco,dropLabel);
  const address=doc.createElement('input');
  address.placeholder=tr('addressPlaceholder');
  address.setAttribute('aria-label',address.placeholder);
  address.className='dm-replay-row';
  const assets=doc.createElement('input');
  assets.id='dm-replay-assets';
  assets.className='dm-replay-row';
  assets.placeholder=tr('assetsPlaceholder');
  assets.setAttribute('aria-label',assets.placeholder);
  const open=doc.createElement('button');
  open.type='button';
  open.className='dm-replay-refresh';
  open.textContent=tr('openPathBtn');
  open.onclick=()=>adapter.openReplay?.(address.value.trim(),assets.value.trim());
  address.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      open.click();
    }
  });
  const openDir=doc.createElement('button');
  openDir.type='button';
  openDir.className='dm-replay-refresh';
  openDir.textContent=tr('openDirBtn');
  openDir.onclick=()=>adapter.openReplayDir?.();
  drop.onclick=()=>{
    if (adapter.mode==='native') {
      adapter.openReplay?.('',assets.value.trim());
    } else {
      file.click();
    }
  };
  const select=(f?:File)=>{
    if (!f || !/\.dmrec$/i.test(f.name)) return;
    if (adapter.mode==='native' && !('path' in f)) {
      // Standard WebViews hide the full path. Resolve against Rust's local
      // catalog only if the basename has a unique match.
      const matches=[...list.querySelectorAll<HTMLElement>('[data-path]')].filter(b=>b.dataset.path?.split(/[\\/]/).at(-1)===f.name);
      if (matches.length===1) matches[0].click();
      else {
        address.value=f.name;address.select();
        dropLabel.textContent=tr('enterFullPathHint',{name:f.name});
      }
    } else adapter.openReplay?.(f,assets.value.trim());
    file.value='';
  };
  file.onchange=()=>select(file.files?.[0]);
  drop.ondragover=e=>e.preventDefault();
  drop.ondrop=e=>{e.preventDefault();select(e.dataTransfer?.files[0]);};
  list.id='dm-replay-list';
  reload.type='button';
  reload.className='dm-replay-refresh';
  reload.textContent=tr('refreshArchives');
  const head=doc.createElement('div');
  head.className='dm-replay-head';
  head.append(title);

  // Web mode multi-server source picker state
  let currentWebSource = adapter.mode === 'web' ? readStoredSource(doc) : '';
  let customMode = false;
  let sourceSelect: HTMLSelectElement | null = null;
  let customWrap: HTMLDivElement | null = null;
  let customInput: HTMLInputElement | null = null;
  let nativeDatalist: HTMLDataListElement | null = null;

  const populateNativeDatalist = () => {
    if (!nativeDatalist) return;
    nativeDatalist.replaceChildren();
    for (const s of sources) {
      const opt = doc.createElement('option');
      opt.value = s.url;
      opt.label = s.label;
      nativeDatalist.append(opt);
    }
  };

  const syncWebSourceSelect = () => {
    if (!sourceSelect || !customWrap || !customInput) return;
    sourceSelect.replaceChildren();

    const optThis = doc.createElement('option');
    optThis.value = '';
    optThis.textContent = tr('sourceThisSite');
    sourceSelect.append(optThis);

    for (const s of sources) {
      const opt = doc.createElement('option');
      opt.value = s.url;
      const host = hostDisplay(s.url);
      opt.textContent = s.label && s.label !== host ? `${s.label} · ${host}` : host;
      sourceSelect.append(opt);
    }

    const optCustom = doc.createElement('option');
    optCustom.value = CUSTOM_SOURCE_VALUE;
    optCustom.textContent = tr('sourceCustom');
    sourceSelect.append(optCustom);

    if (customMode) {
      sourceSelect.value = CUSTOM_SOURCE_VALUE;
    } else if (!currentWebSource) {
      sourceSelect.value = '';
    } else if (sources.some((s) => s.url === currentWebSource)) {
      sourceSelect.value = currentWebSource;
    } else {
      customMode = true;
      sourceSelect.value = CUSTOM_SOURCE_VALUE;
      customInput.value = currentWebSource;
    }
    customWrap.hidden = !customMode;
  };

  const pickWebSource = (url: string) => {
    customMode = false;
    currentWebSource = url.trim();
    writeStoredSource(doc, currentWebSource);
    if (customInput) customInput.value = currentWebSource;
    syncWebSourceSelect();
    void load();
  };

  const renderHubHint = () => {
    showingHubHint = true;
    list.replaceChildren();
    const box = doc.createElement('div');
    box.className = 'dm-replay-hub-hint';
    const msg = doc.createElement('p');
    msg.className = 'dm-replay-hub-title';
    msg.textContent = sources.length > 0 ? tr('hubSelectServerHint') : tr('hubNoDirectoryHint');
    box.append(msg);

    if (sources.length > 0) {
      const picksLabel = doc.createElement('div');
      picksLabel.className = 'dm-replay-quick-label';
      picksLabel.textContent = tr('quickPickServers');
      const picks = doc.createElement('div');
      picks.className = 'dm-replay-quick-picks';
      for (const s of sources.slice(0, 8)) {
        const pill = doc.createElement('button');
        pill.type = 'button';
        pill.className = 'dm-replay-quick-btn';
        pill.dataset.replaySource = s.url;
        pill.textContent = s.label || hostDisplay(s.url);
        pill.title = s.url;
        pill.onclick = () => pickWebSource(s.url);
        picks.append(pill);
      }
      const customPill = doc.createElement('button');
      customPill.type = 'button';
      customPill.className = 'dm-replay-quick-btn dm-replay-quick-custom';
      customPill.textContent = tr('sourceCustom');
      customPill.onclick = () => {
        customMode = true;
        syncWebSourceSelect();
        customInput?.focus();
      };
      picks.append(customPill);
      box.append(picksLabel, picks);
    }
    list.append(box);
  };

  const activeTargetAddress = () => {
    if (adapter.mode === 'native') return address.value.trim();
    if (customMode) return customInput?.value.trim() ?? '';
    return currentWebSource;
  };

  const load = async () => {
    const seq = ++loadSeq;
    showingHubHint = false;
    const statusMsg = doc.createElement('p');
    statusMsg.className = 'dm-replay-status-msg';
    statusMsg.textContent = tr('loadingRecordings');
    list.replaceChildren(statusMsg);
    try {
      const target = activeTargetAddress();
      const records = await adapter.listReplays?.(target);
      if (seq !== loadSeq) return;
      if (records) showArchiveList(list, adapter, records, locale);
    } catch (err) {
      if (seq !== loadSeq) return;
      const code = (err as { code?: string } | null)?.code;
      if (adapter.mode === 'web' && code === 'hub_no_local_replays') {
        renderHubHint();
        return;
      }
      const msg = doc.createElement('p');
      msg.className = 'dm-replay-status-msg';
      if (adapter.mode === 'web' && code === 'server_replays_disabled') {
        msg.textContent = tr('serverReplaysDisabled');
      } else if (adapter.mode === 'web' && code === 'cors_or_network') {
        msg.textContent = tr('serverReplaysCorsError');
      } else {
        msg.textContent = tr('archivesUnavailable');
      }
      list.replaceChildren(msg);
    }
  };

  const actions=doc.createElement('div');
  actions.className='dm-replay-actions';
  if (adapter.mode==='native') {
    nativeDatalist = doc.createElement('datalist');
    nativeDatalist.id = 'dm-replay-server-datalist';
    address.setAttribute('list', nativeDatalist.id);
    populateNativeDatalist();
    actions.append(open);
    if (adapter.openReplayDir) actions.append(openDir);
    actions.append(reload);
    root.append(head,file,drop,address,nativeDatalist,assets,actions,list);
  } else {
    const sourceBar = doc.createElement('div');
    sourceBar.className = 'dm-replay-source-bar';
    const sourceLabel = doc.createElement('label');
    sourceLabel.className = 'dm-replay-source-label';
    sourceLabel.htmlFor = 'dm-replay-source-select';
    sourceLabel.textContent = tr('sourceLabel');

    sourceSelect = doc.createElement('select');
    sourceSelect.id = 'dm-replay-source-select';
    sourceSelect.className = 'dm-replay-source-select';
    sourceSelect.setAttribute('aria-label', tr('sourceLabel'));

    customWrap = doc.createElement('div');
    customWrap.className = 'dm-replay-source-custom';
    customWrap.hidden = true;

    customInput = doc.createElement('input');
    customInput.id = 'dm-replay-source-input';
    customInput.type = 'url';
    customInput.className = 'dm-replay-source-input';
    customInput.placeholder = tr('sourceCustomPlaceholder');
    customInput.setAttribute('aria-label', tr('sourceCustomPlaceholder'));

    const loadCustomBtn = doc.createElement('button');
    loadCustomBtn.type = 'button';
    loadCustomBtn.className = 'dm-replay-refresh';
    loadCustomBtn.textContent = tr('sourceLoadBtn');

    const submitCustom = () => {
      const val = customInput?.value.trim() ?? '';
      currentWebSource = val;
      writeStoredSource(doc, val);
      void load();
    };
    loadCustomBtn.onclick = submitCustom;
    customInput.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        submitCustom();
      }
    });
    customWrap.append(customInput, loadCustomBtn);

    sourceSelect.addEventListener('change', () => {
      const val = sourceSelect!.value;
      if (val === CUSTOM_SOURCE_VALUE) {
        customMode = true;
        customWrap!.hidden = false;
        customInput!.focus();
        return;
      }
      customMode = false;
      customWrap!.hidden = true;
      currentWebSource = val;
      writeStoredSource(doc, val);
      void load();
    });

    syncWebSourceSelect();
    sourceBar.append(sourceLabel, sourceSelect, customWrap);
    head.append(reload);
    root.append(head, file, drop, sourceBar, list);
  }
  reload.onclick=()=>void load();
  void load();

  return {
    updateSources(nextSources: ReplaySourceOption[]) {
      sources = [...nextSources];
      if (adapter.mode === 'native') {
        populateNativeDatalist();
        return;
      }
      const hadCustomSaved = customMode && currentWebSource && sources.some((s) => s.url === currentWebSource);
      if (hadCustomSaved) customMode = false;
      syncWebSourceSelect();
      if (showingHubHint) renderHubHint();
    },
    reload: load,
  };
}
