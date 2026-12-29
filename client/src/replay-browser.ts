import type { LauncherHostAdapter } from './launcher-core.js';
import type { Locale } from './i18n-locales.js';
import { detectDocumentLocale, formatReplayBytes, formatReplayDuration, replayText } from './replay-i18n.js';

export interface ReplayListing {
  id?:string; round_id?:string | number; path?:string; name?:string; map_name?:string;
  world_name?:string; duration_ms?:number; byte_len?:number; size_bytes?:number;
  mobs?:number; players?:number; player_count?:number;
  markers?:unknown[] | number; marker_count?:number;
}
export function showArchiveList(root:HTMLElement, adapter:LauncherHostAdapter, records:ReplayListing[], explicitLocale?:Locale) {
  const doc=root.ownerDocument;
  const locale=detectDocumentLocale(doc, explicitLocale);
  const tr=(key:Parameters<typeof replayText>[1], vars?:Record<string, string | number>)=>replayText(locale, key, vars);
  root.replaceChildren();
  if (!records.length) root.textContent=tr('noRecordings');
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
        try { Object.assign(r,await adapter.replayDetails!(id));describe(); }
        catch { loading=false; }
      };
    }
    b.append(title,meta);
    b.onclick=()=>adapter.openReplay?.(r.path || '/api/replays/'+encodeURIComponent(id)+'/file',doc.querySelector<HTMLInputElement>('#dm-replay-assets')?.value.trim());
    const localPath = r.path && !/^https?:/.test(r.path) ? r.path : '';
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
export function replayBrowser(root:HTMLElement, adapter:LauncherHostAdapter, explicitLocale?:Locale) {
  const doc=root.ownerDocument;
  const locale=detectDocumentLocale(doc, explicitLocale);
  const tr=(key:Parameters<typeof replayText>[1], vars?:Record<string, string | number>)=>replayText(locale, key, vars);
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
  const actions=doc.createElement('div');
  actions.className='dm-replay-actions';
  if (adapter.mode==='native') {
    actions.append(open);
    if (adapter.openReplayDir) actions.append(openDir);
    actions.append(reload);
    root.append(head,file,drop,address,assets,actions,list);
  } else {
    head.append(reload);
    root.append(head,file,drop,list);
  }
  const load=async ()=>{
    list.textContent=tr('loadingRecordings');
    try {
      const records=await adapter.listReplays?.(address.value.trim());
      if (records) showArchiveList(list,adapter,records,locale);
    } catch { list.textContent=tr('archivesUnavailable'); }
  };
  reload.onclick=load;
  void load();
}
