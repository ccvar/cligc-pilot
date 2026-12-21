import { SFTP_TRANSFER_HISTORY_KEY, type TransferRecord, readTransferHistory, serializeTransferHistory, addTransfer, createTransfer, type TransferUpdate, updateTransfer, type TransferFinalStatus, finishTransfer, isTransferActive } from '$lib/sftpTransfers';
import { onDestroy } from 'svelte';
import { revealItemInDir } from '@tauri-apps/plugin-opener';
import { invoke, Channel } from '@tauri-apps/api/core';
import { type SftpDropTarget, resolveSftpDropTarget, localFileBasename } from '$lib/sftpDrop';
import { fitFileMenu, copyTargetName, selectSftpPaths, sftpSelectionRoots } from '$lib/sftpFiles';
import { open, save as saveDialog } from '@tauri-apps/plugin-dialog';
import { pilotWindowLabel, isMac } from './env';
import { app, say, confirmDialog } from './app.svelte.js';
import { friendly } from '$lib/friendlyError';
import { missingSshCredential, repairActiveSshCredential, workbench, bytesToB64 } from './workbench.svelte.js';
import { sftpEdit } from './editor.svelte.js';

// ---------- 远程文件（SFTP，走终端同一条 SSH 会话） ----------
// 视图＝可展开的树：sftpPath 是树根，每个目录的孩子按需加载后缓存在 sftpKids 里。
type SftpEntry = { name: string; dir: boolean; link: boolean; perms: string; size: number; mtime: number };
type SftpRow = SftpEntry & { path: string; depth: number };
type DownloadProgress = { phase: string; bytes: number; total_bytes: number; files: number; total_files: number; skipped: number };
type DownloadResult = { path: string; drag_id: string | null; skipped: number };
type SftpDragEvent = { phase: 'dragging' | 'dropped' | 'completed' | 'cancelled' | 'error'; path?: string; error?: string };
type LocalDropEntry = { name: string; size: number; mtime: number; directory: boolean | null };
type LocalDropCapture = { token: string; count: number };
type LocalDropProbe = { capture: Promise<LocalDropCapture | null>; entries: LocalDropEntry[] };
// ---- 列宽可拖（名称是弹性列，吃掉剩下的宽度）----
// 手柄在每个定宽列的**左边缘**上：拖它就是拖这一列的左边，往右拖＝这列变窄，名称随之变宽。
// 这样手柄始终跟着鼠标走，三根手柄的行为也一致。
type ColKey = 'perm' | 'size' | 'date';

const sftpHistoryKey = `${SFTP_TRANSFER_HISTORY_KEY}:${pilotWindowLabel}`;
const COL_MIN: Record<ColKey, number> = { perm: 62, size: 48, date: 92 };
const COL_MAX: Record<ColKey, number> = { perm: 200, size: 160, date: 240 };
const COL_DEF: Record<ColKey, number> = { perm: 96, size: 76, date: 128 };

/** 一台机器的文件面板：目录树、展开、选中、加载状态。每台一份——分屏时每个窗格各显示自己那台的。 */
export class SftpView {
  readonly connId: string;
  sftpPath = $state('');
  sftpPathDraft = $state('');
  sftpKids = $state<Record<string, SftpEntry[]>>({}); // 目录路径 → 它的孩子
  sftpOpenDirs = $state(new Set<string>());
  sftpLoading = $state<Record<string, boolean>>({});
  selected = $state(new Set<string>());
  anchor = '';
  removing = $state(false);
  get sftpSel(): string { return this.selected.size === 1 ? [...this.selected][0] : ''; }
  set sftpSel(path: string) {
    this.selected = new Set(path ? [path] : []);
    this.anchor = path;
  }
  select(path: string, event: MouseEvent) {
    if (!event.shiftKey && !event.ctrlKey && !event.metaKey) { this.sftpSel = path; return; }
    const paths = this.sftpRows.filter(r => !isSftpDeleting(r.path, this.connId)).map(r => r.path);
    const result = selectSftpPaths(paths, this.selected, this.anchor, path, event);
    this.selected = result.selected;
    this.anchor = result.anchor;
  }
  pruneSelection() {
    const visible = new Set(this.sftpRows.map(r => r.path));
    this.selected = new Set([...this.selected].filter(p => visible.has(p)));
    if (!visible.has(this.anchor)) this.anchor = '';
  }
  sftpBusy = $state(false);
  sftpNavigating = $state(false);
  sftpErr = $state('');
  /** 第几次换目录：只有最后一次的结果算数（前一次还没读完又点了别的，旧的读完了不去动忙闲、报错） */
  navSeq = 0;
  // 树 → 扁平行（只把展开着的目录的孩子摊进来）。
  // 让调用方直接追踪路径和目录缓存，避免复用面板时沿用旧的派生列表。
  get sftpRows() {
    const out: SftpRow[] = [];
    const walk = (dir: string, depth: number) => {
      for (const e of sortRows(this.sftpKids[dir] ?? [])) {
        const p = sftpJoin(dir, e.name);
        out.push({ ...e, path: p, depth });
        if (e.dir && !e.link && this.sftpOpenDirs.has(p)) walk(p, depth + 1);
      }
    };
    if (this.sftpPath) walk(this.sftpPath, 0);
    return out;
  }
  get sftpSelectedRow() { return this.sftpRows.find((row) => row.path === this.sftpSel); }
  sftpPathEdit = $state(false);
  sftpPathEl = $state<HTMLInputElement | null>(null);
  listEl = $state<HTMLDivElement | null>(null);
  crumbEl = $state<HTMLElement | null>(null);
  constructor(connId: string) { this.connId = connId; }
}
/** 还没建好的面板先显示这个空的（模板里不能现建状态） */
export const EMPTY_VIEW = new SftpView('');

class SftpState {
  // 每台机器的文件面板（连接 id → 面板）；sftpConnId 是「现在在操作哪一个」：
  // 默认是当前机器，在哪个窗格的文件面板里点、右键、拖文件进来，就切到那一个。下面那些操作都作用在它上面
  views = $state<Record<string, SftpView>>({});
  // 手动断开了的机器：文件面板不自动连回去，等你点「重新连接」或终端重新连上
  closed = $state(new Set<string>());
  sftpConnId = $state('');
  get cur(): SftpView | undefined { return this.views[this.sftpConnId]; }
  get sftpPath() { return this.cur?.sftpPath ?? ''; }
  set sftpPath(x: string) { if (this.cur) this.cur.sftpPath = x; }
  get sftpPathDraft() { return this.cur?.sftpPathDraft ?? ''; }
  set sftpPathDraft(x: string) { if (this.cur) this.cur.sftpPathDraft = x; }
  get sftpKids() { return this.cur?.sftpKids ?? {}; }
  set sftpKids(x: Record<string, SftpEntry[]>) { if (this.cur) this.cur.sftpKids = x; }
  get sftpOpenDirs() { return this.cur?.sftpOpenDirs ?? new Set<string>(); }
  set sftpOpenDirs(x: Set<string>) { if (this.cur) this.cur.sftpOpenDirs = x; }
  get sftpSel() { return this.cur?.sftpSel ?? ''; }
  set sftpSel(x: string) { if (this.cur) this.cur.sftpSel = x; }
  get sftpBusy() { return this.cur?.sftpBusy ?? false; }
  set sftpBusy(x: boolean) { if (this.cur) this.cur.sftpBusy = x; }
  get sftpErr() { return this.cur?.sftpErr ?? ''; }
  set sftpErr(x: string) { if (this.cur) this.cur.sftpErr = x; }
  get sftpRows(): SftpRow[] { return this.cur?.sftpRows ?? []; }
  get sftpSelectedRow(): SftpRow | undefined { return this.cur?.sftpSelectedRow; }
  sftpSort = $state<{ key: 'name' | 'size' | 'mtime'; asc: boolean }>({ key: 'name', asc: true });
  sftpXfer = $state(''); // 上传/下载进行中的提示文案
  sftpDownloadTask = $state<null | { id: string; name: string; drag: boolean; started: boolean; cancelling: boolean; progress: DownloadProgress | null }>(null);
  sftpUploadTask = $state<null | { id: string; started: boolean; cancelling: boolean }>(null);
  sftpNativeDragging = $state(false);
  sftpTransfers = $state<TransferRecord[]>(loadSftpTransfers());
  sftpHistoryTimer: ReturnType<typeof setTimeout> | undefined;
  sftpCancellableIds = $derived([this.sftpDownloadTask, this.sftpUploadTask].filter(task => task?.started).map(task => task!.id));
  sftpFileOver = $state(false);
  sftpDropTarget = $state<SftpDropTarget | null>(null);
  sftpDropCapture: Promise<LocalDropCapture | null> | null = null;
  sftpClipboard = $state<null | { connId: string; entries: Pick<SftpRow, 'path' | 'name' | 'dir'>[] }>(null);
  // connId + path：切换服务器时，旧服务器仍在进行的删除不会误伤当前列表状态。
  sftpDeleting = $state(new Set<string>());
  // 重命名 / 粘贴先在列表里改好（新名字、新条目），这里记着还没等到服务器确认的：行变淡、名字后面写「重命名中…」「粘贴中…」
  sftpPending = $state<Record<string, string>>({});
  colW = $state(loadColW());
  // ---- 右键菜单 ----
  fctxMenu = $state<null | { x: number; y: number; connId: string; row: SftpRow | null }>(null);
  fctxMenuEl = $state<HTMLDivElement | null>(null);
  // 新建文件夹 / 文件使用弹窗；重命名单独在列表中原地编辑。
  fsAsk = $state<null | { mode: 'mkdir' | 'create'; connId: string; dir: string; from: string; value: string; busy: boolean; err: string }>(null);
  fileRename = $state<null | { connId: string; path: string; name: string; directory: boolean; value: string; busy: boolean; err: string }>(null);
}

export const sftp = new SftpState();

export function retryOrRepairSftp(v: SftpView | undefined = sftp.cur) {
  if (!v) return;
  if (missingSshCredential(v.sftpErr)) repairActiveSshCredential();
  else void sftpGo(v.sftpPath, v);
}
function loadSftpTransfers(): TransferRecord[] {
  try { return readTransferHistory(localStorage.getItem(sftpHistoryKey)); } catch { return []; }
}
function persistSftpTransfers(immediate = false) {
  const save = () => {
    sftp.sftpHistoryTimer = undefined;
    try { localStorage.setItem(sftpHistoryKey, serializeTransferHistory(sftp.sftpTransfers)); } catch { /* Storage may be unavailable or full. */ }
  };
  if (immediate) { clearTimeout(sftp.sftpHistoryTimer); save(); }
  else if (!sftp.sftpHistoryTimer) sftp.sftpHistoryTimer = setTimeout(save, 250);
}
function addSftpTransfer(id: string, name: string, direction: 'upload' | 'download', connId: string, remotePath: string, localPath?: string, phase = 'connecting') {
  const conn = app.conns.find(c => c.id === connId);
  sftp.sftpTransfers = addTransfer(sftp.sftpTransfers, createTransfer({ id, name, direction, connId, connectionName: conn?.remark?.trim() || conn?.name || '远程连接', remotePath, localPath, phase, status: phase === 'dragging' ? 'queued' : 'running' }));
  persistSftpTransfers(true);
}
function updateSftpTransfer(id: string, patch: TransferUpdate) {
  sftp.sftpTransfers = updateTransfer(sftp.sftpTransfers, id, patch);
  persistSftpTransfers();
}
function progressSftpTransfer(id: string, p: DownloadProgress) {
  updateSftpTransfer(id, { status: 'running', phase: p.phase, bytes: p.bytes, totalBytes: p.total_bytes, files: p.files, totalFiles: p.total_files });
}
function finishSftpTransfer(id: string, status: TransferFinalStatus, patch: TransferUpdate = {}) {
  sftp.sftpTransfers = finishTransfer(sftp.sftpTransfers, id, status, patch);
  persistSftpTransfers(true);
}
export function clearSftpTransfers() { sftp.sftpTransfers = sftp.sftpTransfers.filter(isTransferActive); persistSftpTransfers(true); }
export async function revealSftpTransfer(record: TransferRecord) {
  if (!record.localPath || record.status !== 'completed' || record.direction !== 'download') return;
  try { await revealItemInDir(record.localPath); } catch (e) { say(String(e), 'err'); }
}
export async function cancelSftpTransfer(id: string) {
  if (sftp.sftpDownloadTask?.id === id) return cancelSftpDownload();
  if (sftp.sftpUploadTask?.id !== id || !sftp.sftpUploadTask.started || sftp.sftpUploadTask.cancelling) return;
  sftp.sftpUploadTask = { ...sftp.sftpUploadTask, cancelling: true };
  updateSftpTransfer(id, { cancelling: true });
  try { await invoke('sftp_cancel_download', { transferId: id }); }
  catch (e) {
    if (sftp.sftpUploadTask?.id === id) sftp.sftpUploadTask = { ...sftp.sftpUploadTask, cancelling: false };
    updateSftpTransfer(id, { cancelling: false });
    say(String(e), 'err');
  }
}
function beginSftpLocalDrop() {
  if (!isMac || sftp.sftpDropCapture) return;
  // Native code binds this one-use token to a real drag sequence and window,
  // never to a stale drag pasteboard or the general clipboard.
  const capture = invoke<LocalDropCapture>('sftp_capture_local_drop');
  // A hover can be abandoned without a drop. Suppress an unhandled rejection
  // here, but retain the rejection so an accepted drop fails closed.
  void capture.catch(() => {});
  sftp.sftpDropCapture = capture;
}
function discardSftpLocalDrop() {
  const capture = sftp.sftpDropCapture;
  sftp.sftpDropCapture = null;
  if (capture) void capture.then(result => {
    if (result) void invoke('sftp_discard_local_drop', { token: result.token }).catch(() => {});
  }).catch(() => {});
}
function sftpDropTargetAt(e: DragEvent): SftpDropTarget | null {
  const element = e.target instanceof Element ? e.target : null;
  const path = element?.closest<HTMLElement>('[data-sftp-drop-path]')?.dataset.sftpDropPath;
  const hoveredRow = path ? sftp.sftpRows.find(row => row.path === path) : undefined;
  const dir = hoveredRow?.dir && !hoveredRow.link ? hoveredRow.path : sftp.sftpPath;
  return resolveSftpDropTarget({ connId: sftp.sftpConnId, remoteDir: sftp.sftpPath, busy: sftp.sftpBusy,
    transferring: !!sftp.sftpXfer, nativeDragging: sftp.sftpNativeDragging,
    insidePanel: !!element && (e.currentTarget as HTMLElement).contains(element), hoveredRow,
    targetDeleting: isSftpDeleting(dir) });
}
function localDropEntries(data: DataTransfer, files: File[]): LocalDropEntry[] {
  // Read protected drag items synchronously, before any IPC/await clears them.
  const items = Array.from(data.items).filter(item => item.kind === 'file');
  return files.map((file, index) => {
    let directory: boolean | null = null;
    try { const entry = items[index]?.webkitGetAsEntry?.(); if (entry) directory = entry.isDirectory; } catch { /* Non-filesystem drag. */ }
    return { name: file.name, size: file.size, mtime: file.lastModified, directory };
  });
}
function sftpDeletingKey(connId: string, path: string): string { return `${connId}\n${path}`; }
export function isSftpDeleteTarget(path: string, connId = sftp.sftpConnId): boolean { return sftp.sftpDeleting.has(sftpDeletingKey(connId, path)); }
export function isSftpDeleting(path: string, connId = sftp.sftpConnId): boolean {
  if (!sftp.sftpDeleting.size) return false;
  for (let p = path; p; p = p.slice(0, Math.max(0, p.lastIndexOf('/')))) {
    if (sftp.sftpDeleting.has(sftpDeletingKey(connId, p))) return true;
  }
  return false;
}
export function sftpPendingLabel(path: string, connId = sftp.sftpConnId): string { return sftp.sftpPending[sftpDeletingKey(connId, path)] ?? ''; }
function setPending(connId: string, path: string, label: string) {
  const k = sftpDeletingKey(connId, path);
  const n = { ...sftp.sftpPending };
  if (label) n[k] = label; else delete n[k];
  sftp.sftpPending = n;
}
/** 直接改本地缓存的目录列表（不等服务器重新列一遍） */
function patchKids(v: SftpView, dir: string, f: (list: SftpEntry[]) => SftpEntry[]) {
  const list = v.sftpKids[dir];
  if (list) v.sftpKids = { ...v.sftpKids, [dir]: f(list) };
}
function sftpJoin(dir: string, name: string): string { return dir === '/' ? '/' + name : dir + '/' + name; }
export function parentOf(p: string): string { return p.replace(/\/[^/]+\/?$/, '') || '/'; }
function baseOf(p: string): string { return p.split('/').filter(Boolean).pop() || p; }
function sortRows(list: SftpEntry[]): SftpEntry[] {
  const { key, asc } = sftp.sftpSort;
  const sign = asc ? 1 : -1;
  return [...list].sort((a, b) => {
    if (key === 'size') return sign * (a.size - b.size);
    if (key === 'mtime') return sign * (a.mtime - b.mtime);
    return sign * a.name.localeCompare(b.name, 'zh-Hans-CN', { numeric: true });
  });
}
export function setSort(key: 'name' | 'size' | 'mtime') {
  sftp.sftpSort = sftp.sftpSort.key === key ? { key, asc: !sftp.sftpSort.asc } : { key, asc: true };
}
function loadColW(): Record<ColKey, number> {
  try {
    const raw = JSON.parse(localStorage.getItem('cligc.pilot.sftpCols') || '{}');
    const pick = (k: ColKey) => {
      const n = Number(raw[k]);
      return Number.isFinite(n) && n >= COL_MIN[k] && n <= COL_MAX[k] ? n : COL_DEF[k];
    };
    return { perm: pick('perm'), size: pick('size'), date: pick('date') };
  } catch { return { ...COL_DEF }; }
}
function saveColW() { try { localStorage.setItem('cligc.pilot.sftpCols', JSON.stringify(sftp.colW)); } catch { /* */ } }
function setColW(k: ColKey, w: number) {
  sftp.colW = { ...sftp.colW, [k]: Math.min(COL_MAX[k], Math.max(COL_MIN[k], Math.round(w))) };
}
export function startColDrag(e: MouseEvent, k: ColKey) {
  e.preventDefault();
  e.stopPropagation(); // 别让这一下变成「点了列头去排序」
  const x0 = e.clientX;
  const w0 = sftp.colW[k];
  const onMove = (ev: MouseEvent) => setColW(k, w0 - (ev.clientX - x0));
  const onUp = () => {
    document.removeEventListener('mousemove', onMove);
    document.removeEventListener('mouseup', onUp);
    document.body.style.cursor = '';
    saveColW();
  };
  document.body.style.cursor = 'col-resize';
  document.addEventListener('mousemove', onMove);
  document.addEventListener('mouseup', onUp);
}
// 键盘也能调（手柄是个 button，Tab 得到）
export function onColKey(e: KeyboardEvent, k: ColKey) {
  const d = e.key === 'ArrowLeft' ? 8 : e.key === 'ArrowRight' ? -8 : 0;
  if (!d) return;
  e.preventDefault();
  setColW(k, sftp.colW[k] + d);
  saveColW();
}
/** 读一个目录的孩子进缓存。force=true 时无视缓存重读（改动后刷新用）。v：哪台机器的面板（默认正在操作的那个）。 */
export async function loadDir(path: string, force = false, quiet = false, v: SftpView | undefined = sftp.cur): Promise<boolean> {
  if (!v) return false;
  if (!force && v.sftpKids[path]) return true;
  const seq = v.navSeq;
  v.sftpLoading = { ...v.sftpLoading, [path]: true };
  try {
    const list = await invoke<SftpEntry[]>('sftp_list', { connId: v.connId, path });
    if (seq !== v.navSeq) return false;
    v.sftpKids = { ...v.sftpKids, [path]: list };
    return true;
  } catch (e) {
    if (seq !== v.navSeq) return false;
    if (path === v.sftpPath) v.sftpErr = String(e); else if (!quiet) say(String(e), 'err');
    return false;
  } finally {
    if (seq === v.navSeq) v.sftpLoading = { ...v.sftpLoading, [path]: false };
  }
}
// 每个连接上次打开的目录（存在本机）：切换连接、重开应用后回到那里，不再每次从 home 起步
const LAST_KEY = 'cligc.pilot.sftpLastDir';
function lastDirs(): Record<string, string> { try { return JSON.parse(localStorage.getItem(LAST_KEY) || '{}') || {}; } catch { return {}; } }
export function lastDir(connId: string): string { return lastDirs()[connId] ?? ''; }
function rememberDir(connId: string, path: string) {
  try { localStorage.setItem(LAST_KEY, JSON.stringify({ ...lastDirs(), [connId]: path })); } catch { /* */ }
}
/** 换树根（path 为空＝去 home）。 */
/** 换目录随时都能点：后台刷新、上一个目录还在读的时候也不挡（原来那几秒里面包屑和「上一级」是灰的，点了没反应）。
 *  连点几次以最后一次为准。 */
export async function sftpGo(path: string, v: SftpView | undefined = sftp.cur) {
  if (!v) return;
  const seq = ++v.navSeq;
  v.sftpBusy = true; v.sftpErr = '';
  v.sftpNavigating = true;
  v.sftpLoading = {};
  try {
    const p = path || await invoke<string>('sftp_home', { connId: v.connId });
    if (seq !== v.navSeq) return;
    v.sftpPath = p; v.sftpPathDraft = p; v.sftpSel = '';
    v.sftpOpenDirs = new Set();
    // 目标目录重新读取失败时，不把上次成功的列表当作本次结果。
    delete v.sftpKids[p];
    if (await loadDir(p, true, false, v) && seq === v.navSeq) rememberDir(v.connId, p);
  } catch (e) { if (seq === v.navSeq) v.sftpErr = friendly(e); }
  finally {
    if (seq === v.navSeq) {
      v.sftpNavigating = false;
      v.sftpBusy = false;
    }
  }
}
/** 断开连接后丢掉这台的文件列表：下次打开再重新读（不然一刷新又把连接悄悄连回去） */
export function forgetSftpView(connId: string) {
  if (sftp.sftpClipboard?.connId === connId) sftp.sftpClipboard = null;
  sftp.closed = new Set(sftp.closed).add(connId);
  if (!sftp.views[connId]) return;
  const { [connId]: _gone, ...rest } = sftp.views;
  sftp.views = rest;
}
/** 断开过的重新打开文件面板（会重新连上） */
export function reopenSftpView(connId: string) {
  if (!sftp.closed.has(connId)) return;
  const n = new Set(sftp.closed); n.delete(connId); sftp.closed = n;
  ensureSftpView(connId);
}
/** 某个窗格要显示这台机器的文件：第一次就建一个面板、回到上次打开的目录（没有或已经不在了就从 home 起步）；
 *  建过的直接显示，后台悄悄刷新一次（SFTP 连接本身后端一直留着）。 */
export function ensureSftpView(connId: string) {
  if (!connId || sftp.closed.has(connId)) return;
  const had = sftp.views[connId];
  if (had) { void sftpRefresh(had); return; }
  const v = new SftpView(connId);
  sftp.views = { ...sftp.views, [connId]: v };
  const last = lastDir(connId);
  const initial = sftpGo(last, v);
  const seq = v.navSeq;
  void initial.then(() => { if (last && seq === v.navSeq && v.sftpErr) void sftpGo('', v); });
}
export function sftpUp(v: SftpView | undefined = sftp.cur) {
  if (!v?.sftpPath || v.sftpPath === '/') return;
  void sftpGo(parentOf(v.sftpPath), v);
}
export function startPathEdit(v: SftpView | undefined = sftp.cur) { if (!v) return; v.sftpPathDraft = v.sftpPath; v.sftpPathEdit = true; }
export function commitPath(v: SftpView | undefined = sftp.cur) {
  if (!v) return;
  const p = v.sftpPathDraft.trim();
  v.sftpPathEdit = false;
  if (p && p !== v.sftpPath) void sftpGo(p, v);
}
/** 刷新：重读当前展开着的每一层，**保留展开状态**（sftpGo 是「换根」，会把整棵树收起来）。 */
export async function sftpRefresh(v: SftpView | undefined = sftp.cur) {
  if (!v || !v.sftpPath || v.sftpBusy) return;
  const seq = v.navSeq;
  v.sftpBusy = true; v.sftpErr = '';
  try {
    const dirs = [v.sftpPath, ...v.sftpOpenDirs];
    const ok = await Promise.all(dirs.map((d) => loadDir(d, true, true, v))); // 没了的目录下面统一收掉，不用一个个弹错
    if (seq !== v.navSeq) return; // 刷新途中换了目录：这棵树已经不是刚才那棵了
    // 远端已经不在了的目录：连同展开态一起丢掉，别在树里留幽灵行
    const gone = dirs.filter((_, i) => !ok[i] && dirs[i] !== v.sftpPath);
    if (gone.length) {
      const n = new Set(v.sftpOpenDirs);
      const kids = { ...v.sftpKids };
      for (const d of gone) { n.delete(d); delete kids[d]; }
      v.sftpOpenDirs = n; v.sftpKids = kids;
    }
    v.pruneSelection();
  } finally { if (seq === v.navSeq) v.sftpBusy = false; }
}
export async function toggleDir(r: SftpRow) {
  const v = sftp.cur;
  if (!v || isSftpDeleting(r.path)) return;
  if (v.sftpOpenDirs.has(r.path)) { const n = new Set(v.sftpOpenDirs); n.delete(r.path); v.sftpOpenDirs = n; v.pruneSelection(); return; }
  const seq = v.navSeq;
  if (!(await loadDir(r.path, false, false, v)) || seq !== v.navSeq) return;
  v.sftpOpenDirs = new Set(v.sftpOpenDirs).add(r.path);
}
/** 试着把它当目录读一下。不是目录就 false —— 调用方退回按文件处理，不报错。 */
async function isRemoteDir(path: string): Promise<boolean> {
  try { await invoke<SftpEntry[]>('sftp_list', { connId: sftp.sftpConnId, path }); return true; }
  catch { return false; }
}
/** 打开（双击 / 回车 / 右键「打开」）：目录＝**进到里面去**（换根，不是就地展开——展开是前面那个小箭头干的事）；
 *  软链＝先当目录试（sftp 的 readdir 给的是 lstat，指向目录的软链这里 dir=false）；文件＝在线编辑。 */
export async function sftpOpenRow(r: SftpRow) {
  if (isSftpDeleting(r.path)) return;
  const v = sftp.cur;
  if (r.dir && !r.link) { await sftpGo(r.path, v); return; }
  if (r.link && await isRemoteDir(r.path)) { await sftpGo(r.path, v); return; }
  sftpEdit(r.path);
}
export function fmtSize(n: number): string {
  if (n < 1024) return `${n} B`;
  const u = ['KB', 'MB', 'GB', 'TB']; let v = n / 1024; let i = 0;
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  return `${v >= 100 ? Math.round(v) : v.toFixed(1)} ${u[i]}`;
}
export function fmtStamp(secs: number): string {
  if (!secs) return '';
  const d = new Date(secs * 1000);
  const p = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}/${d.getMonth() + 1}/${d.getDate()} ${p(d.getHours())}:${p(d.getMinutes())}`;
}
export function openFctx(e: MouseEvent, row: SftpRow | null) {
  e.preventDefault();
  e.stopPropagation(); // 空白处也不能冒泡到 window 的菜单关闭监听。
  // 不看 sftpBusy：切回来时会在后台悄悄刷新一次，那几秒里右键也要能用；会改动东西的菜单项自己会看忙不忙
  if (!sftp.sftpPath) return;
  if (row && isSftpDeleting(row.path)) return;
  if (row && !sftp.cur?.selected.has(row.path)) sftp.sftpSel = row.path;
  // 贴边时往回收，别让菜单跑出窗口
  sftp.fctxMenu = {
    connId: sftp.sftpConnId,
    x: Math.max(8, Math.min(e.clientX, window.innerWidth - 190)),
    y: Math.max(8, Math.min(e.clientY, window.innerHeight - 320)),
    row,
  };
}
export async function copyPath(p: string) {
  try { await navigator.clipboard.writeText(p); say('已复制路径'); }
  catch { say('复制失败，请手动选择复制', 'err'); }
}
export function copySftpSelected(v: SftpView) {
  const rows = v.sftpRows.filter(r => v.selected.has(r.path));
  if (!rows.length || rows.length !== v.selected.size || v.removing) return;
  const entries = sftpSelectionRoots(rows).map(r => ({ path: r.path, name: r.name, dir: r.dir && !r.link }));
  sftp.sftpClipboard = { connId: v.connId, entries };
  sftp.fctxMenu = null;
  v.listEl?.focus({ preventScroll: true });
  say(`已复制${entries.length === 1 ? '「' + entries[0].name + '」' : ' ' + entries.length + ' 项'}，请到目标目录粘贴`);
}
export async function pasteSftpEntry(dir = sftp.sftpPath, copied = sftp.sftpClipboard) {
  const v = sftp.cur;
  if (!v || !copied || !dir || v.removing || sftp.sftpXfer || isSftpDeleting(dir)) return;
  const { connId, entries } = copied;
  if (connId !== v.connId) { say('只能在同一台服务器内粘贴文件', 'err'); return; }
  if (entries.some(r => r.dir && (dir === r.path || dir.startsWith(r.path + '/')))) {
    say('不能将文件夹粘贴到它自身或其子目录中', 'err');
    return;
  }
  sftp.fctxMenu = null;
  // 目标目录已经列过就直接用（服务器那边复制前还会再查一次目标在不在），省一次往返；没列过才去读
  if (!v.sftpKids[dir]) {
    sftp.sftpXfer = '正在读取目标目录…';
    const ok = await loadDir(dir, true, false, v);
    if (!ok || sftp.views[connId] !== v) { sftp.sftpXfer = ''; return; }
  }
  // 粘贴到子文件夹里：把它展开，看得到新条目
  if (dir !== v.sftpPath && !v.sftpOpenDirs.has(dir)) v.sftpOpenDirs = new Set([...v.sftpOpenDirs, dir]);
  const taken = new Set((v.sftpKids[dir] ?? []).map(item => item.name));
  // 先把要粘贴的条目放进列表（变淡、写「粘贴中…」），复制完一条确认一条
  const jobs = entries.map(entry => {
    const name = copyTargetName(entry.name, entry.dir, taken);
    taken.add(name);
    const src = v.sftpKids[parentOf(entry.path)]?.find(k => k.name === entry.name);
    const row: SftpEntry = { name, dir: entry.dir, link: src?.link ?? false, perms: src?.perms ?? '', size: src?.size ?? 0, mtime: Math.floor(Date.now() / 1000) };
    return { entry, name, row, target: sftpJoin(dir, name) };
  });
  patchKids(v, dir, list => [...list, ...jobs.map(j => j.row)]);
  for (const j of jobs) setPending(connId, j.target, '粘贴中…');
  const errors: string[] = [];
  try {
    for (const [i, j] of jobs.entries()) {
      if (sftp.views[connId] !== v) return;
      sftp.sftpXfer = `正在复制 ${i + 1}/${jobs.length} · ${j.entry.name}`;
      try {
        await invoke('sftp_copy', { connId, from: j.entry.path, to: j.target });
      } catch (e) {
        errors.push(`${j.entry.name}：${String(e)}`);
        patchKids(v, dir, list => list.filter(k => k !== j.row && k.name !== j.name));
      } finally { setPending(connId, j.target, ''); }
    }
    if (sftp.views[connId] !== v) return;
    if (errors.length) say(`${errors.length} 项复制失败，${errors[0]}`, 'err');
    else say(jobs.length === 1 ? `已粘贴「${jobs[0].name}」` : `已粘贴 ${jobs.length} 项`);
  } finally {
    for (const j of jobs) setPending(connId, j.target, '');
    sftp.sftpXfer = '';
  }
  // 后台再列一次，换上服务器上真实的大小、时间和权限
  if (sftp.views[connId] === v) void loadDir(dir, true, true, v);
}
export function duplicateSftpEntry(r: SftpRow) {
  return pasteSftpEntry(sftp.sftpPath, { connId: sftp.sftpConnId, entries: [{ path: r.path, name: r.name, dir: r.dir && !r.link }] });
}
export function openMkdir(dir = sftp.sftpPath) { sftp.fsAsk = { mode: 'mkdir', connId: sftp.sftpConnId, dir, from: '', value: '', busy: false, err: '' }; }
export function openNewFile(dir = sftp.sftpPath) { sftp.fsAsk = { mode: 'create', connId: sftp.sftpConnId, dir, from: '', value: '', busy: false, err: '' }; }
export function openRename(r: SftpRow) {
  sftp.fctxMenu = null;
  if (sftp.fileRename?.busy || isSftpDeleting(r.path) || sftpPendingLabel(r.path)) return;
  sftp.sftpSel = r.path;
  sftp.fileRename = { connId: sftp.sftpConnId, path: r.path, name: r.name, directory: r.dir, value: r.name, busy: false, err: '' };
}
export function focusFileRename(node: HTMLInputElement) {
  // Wait until bind:value has populated the input before selecting the stem.
  queueMicrotask(() => {
    if (!node.isConnected) return;
    node.focus();
    const dot = node.value.lastIndexOf('.');
    node.setSelectionRange(0, !sftp.fileRename?.directory && dot > 0 ? dot : node.value.length);
  });
}
export async function saveFileRename() {
  const edit = sftp.fileRename;
  if (!edit || edit.busy || edit.connId !== sftp.sftpConnId) return;
  const name = edit.value.trim();
  if (!name || name === '.' || name === '..' || /[/\0]/.test(name)) {
    edit.err = '名字不能为空，也不能包含 /、空字符或使用 .、..'; return;
  }
  if (name === edit.name) { sftp.fileRename = null; return; }
  const v = sftp.views[edit.connId];
  const dir = parentOf(edit.path);
  const target = sftpJoin(dir, name);
  // 同名先按手上的列表挡一下（服务器那边改名前还会再查一次）
  if (v?.sftpKids[dir]?.some(entry => entry.name === name)) { edit.err = '同名文件或文件夹已存在，请换一个名字'; return; }
  // 不等服务器：输入框马上收起，列表里先换成新名字（变淡、写「重命名中…」）；失败再换回来、把输入框打开让你改
  const old = v?.sftpKids[dir]?.find(entry => entry.name === edit.name);
  const renamed = old ? { ...old, name } : null;
  const prefix = `${edit.path}/`;
  sftp.fileRename = null;
  if (v && old && renamed) {
    patchKids(v, dir, list => list.map(k => (k === old ? renamed : k)));
    if (v.sftpSel === edit.path) v.sftpSel = target;
    if (v.selected.has(edit.path)) v.selected = new Set([...v.selected].map(p => (p === edit.path ? target : p)));
    v.sftpOpenDirs = new Set([...v.sftpOpenDirs].filter(path => path !== edit.path && !path.startsWith(prefix)));
  }
  setPending(edit.connId, target, '重命名中…');
  try {
    await invoke('sftp_rename', { connId: edit.connId, from: edit.path, to: target });
    setPending(edit.connId, target, '');
    if (v) void loadDir(dir, true, true, v);
  } catch (e) {
    setPending(edit.connId, target, '');
    if (v && old && renamed) {
      patchKids(v, dir, list => list.map(k => (k === renamed ? old : k)));
      if (v.sftpSel === target) v.sftpSel = edit.path;
      if (v.selected.has(target)) v.selected = new Set([...v.selected].map(p => (p === target ? edit.path : p)));
    }
    if (!sftp.fileRename && sftp.sftpConnId === edit.connId) sftp.fileRename = { ...edit, value: name, busy: false, err: String(e) };
    else say(String(e), 'err');
  }
}
export async function confirmFsAsk() {
  if (!sftp.fsAsk || sftp.fsAsk.busy) return;
  const v = sftp.fsAsk.value.trim();
  if (!v) return;
  if (v.includes('/') || v.includes('\0') || v === '.' || v === '..') { sftp.fsAsk.err = '请输入有效名字，不能包含 /、空字符或使用 .、..'; return; }
  sftp.fsAsk.busy = true; sftp.fsAsk.err = '';
  const dir = sftp.fsAsk.dir;
  const connId = sftp.fsAsk.connId;
  try {
    if (sftp.fsAsk.mode === 'mkdir') await invoke('sftp_mkdir', { connId, path: sftpJoin(dir, v) });
    else await invoke('sftp_create_file', { connId, path: sftpJoin(dir, v) });
    sftp.fsAsk = null;
    await loadDir(dir, true, false, sftp.views[connId]);
  } catch (e) { if (sftp.fsAsk) { sftp.fsAsk.err = String(e); sftp.fsAsk.busy = false; } }
}
export async function sftpDeleteSelected(v: SftpView) {
  if (v.removing || v.sftpBusy || sftp.fileRename || app.confirmState) return;
  const { connId, navSeq } = v;
  const selected = v.sftpRows.filter(r => v.selected.has(r.path));
  if (!selected.length || selected.length !== v.selected.size) return;
  const roots = sftpSelectionRoots(selected);
  const dirs = roots.filter(r => r.dir && !r.link).length;
  const count = selected.length;
  const label = count > 1 ? `删除选中的 ${count} 项` : dirs ? '删除文件夹' : '删除文件';
  const paths = roots.map(r => r.path + (r.dir && !r.link ? '/' : '')).join('\n');
  const warning = dirs ? `包含 ${dirs} 个文件夹及其中的全部内容。` : '';
  const keys = roots.map(r => sftpDeletingKey(connId, r.path));
  v.removing = true;
  sftp.fctxMenu = null;
  try {
    const yes = await confirmDialog(`${warning}此操作不可撤销。\n\n${paths}`,
      { title: label + '？', kind: 'danger', confirmText: count > 1 ? `删除 ${count} 项` : dirs ? '删除全部' : '删除' });
    if (!yes || sftp.views[connId] !== v || v.navSeq !== navSeq) return;
    const current = new Map(v.sftpRows.map(r => [r.path, r]));
    if (v.selected.size !== count || selected.some(r => !v.selected.has(r.path) ||
        current.get(r.path)?.dir !== r.dir || current.get(r.path)?.link !== r.link)) {
      say('文件列表已变化，请重新选择', 'err');
      return;
    }
    sftp.sftpDeleting = new Set([...sftp.sftpDeleting, ...keys]);
    const parents = new Set<string>();
    const removed = new Set<string>();
    const errors: string[] = [];
    for (const r of roots) {
      if (sftp.views[connId] !== v) break;
      parents.add(parentOf(r.path));
      try {
        await invoke('sftp_remove', { connId, path: r.path, dir: r.dir && !r.link });
        removed.add(r.path);
      } catch (e) { errors.push(`${r.name}：${String(e)}`); }
    }
    if (v.navSeq === navSeq && sftp.views[connId] === v) {
      const keep = (path: string) => {
        for (let p = path; p && p !== '/'; p = parentOf(p)) if (removed.has(p)) return false;
        return true;
      };
      v.sftpOpenDirs = new Set([...v.sftpOpenDirs].filter(keep));
      v.sftpKids = Object.fromEntries(Object.entries(v.sftpKids).filter(([path]) => keep(path)));
      v.selected = new Set([...v.selected].filter(keep));
      if (!keep(v.anchor)) v.anchor = '';
      for (const dir of parents) {
        if (v.navSeq !== navSeq) break;
        await loadDir(dir, true, false, v);
      }
      if (v.navSeq === navSeq) v.pruneSelection();
    }
    if (errors.length) say(`${errors.length} 项删除失败，${errors[0]}`, 'err');
  } finally {
    const next = new Set(sftp.sftpDeleting);
    for (const key of keys) next.delete(key);
    sftp.sftpDeleting = next;
    v.removing = false;
  }
}
export function sftpDownloadSelected() {
  if (sftp.sftpBusy || sftp.sftpXfer || sftp.sftpNativeDragging) return;
  const row = sftp.sftpRows.find((row) => row.path === sftp.sftpSel);
  if (row && !isSftpDeleting(row.path)) void sftpDownload(row);
}
export async function sftpDownload(r: SftpRow, archive = false) {
  if (sftp.sftpBusy || sftp.sftpXfer || sftp.sftpNativeDragging || isSftpDeleting(r.path)) return;
  const connId = sftp.sftpConnId;
  const directory = r.dir && !r.link;
  sftp.fctxMenu = null;
  sftp.sftpSel = r.path;
  sftp.sftpXfer = `选择 ${r.name} 的保存位置…`;
  let transferId = '';
  try {
    let local: string | null = null;
    if (directory && !archive) {
      const picked = await open({ directory: true, multiple: false, title: `选择「${r.name}」的本地保存目录` });
      local = typeof picked === 'string' ? picked : null;
    } else {
      local = await saveDialog({ defaultPath: archive ? `${r.name}.tar.gz` : r.name, title: `下载 ${r.name}（同名文件不会覆盖）` });
    }
    if (!local) return;
    const id = crypto.randomUUID();
    transferId = id;
    addSftpTransfer(id, r.name, 'download', connId, r.path);
    sftp.sftpDownloadTask = { id, name: r.name, drag: false, started: false, cancelling: false, progress: null };
    sftp.sftpXfer = `下载 ${r.name}…`;
    const onProgress = new Channel<DownloadProgress>();
    onProgress.onmessage = (progress) => {
      if (sftp.sftpDownloadTask?.id === id) sftp.sftpDownloadTask = { ...sftp.sftpDownloadTask, started: true, progress };
      progressSftpTransfer(id, progress);
    };
    const result = await invoke<DownloadResult>('sftp_download_entry', {
      connId, remote: r.path, local, directory, archive, prepareDrag: false, transferId: id, onProgress,
    });
    finishSftpTransfer(id, 'completed', { localPath: result.path, ...(result.skipped ? { error: `跳过 ${result.skipped} 个软链接或特殊文件；如需保留请使用打包下载` } : {}) });
    say(result.skipped ? `已下载到 ${result.path}；跳过 ${result.skipped} 个软链接或特殊文件，如需保留请使用打包下载` : `已下载到 ${result.path}`);
  }
  catch (e) {
    const cancelled = String(e).startsWith('下载已取消');
    if (transferId) finishSftpTransfer(transferId, cancelled ? 'cancelled' : 'failed', { error: String(e) });
    if (cancelled) say('已取消下载'); else say(String(e), 'err');
  }
  finally { sftp.sftpXfer = ''; sftp.sftpDownloadTask = null; }
}
async function cancelSftpDownload() {
  const task = sftp.sftpDownloadTask;
  if (!task?.started || task.cancelling) return;
  sftp.sftpDownloadTask = { ...task, cancelling: true };
  updateSftpTransfer(task.id, { cancelling: true });
  try { await invoke('sftp_cancel_download', { transferId: task.id }); }
  catch (e) {
    if (sftp.sftpDownloadTask?.id === task.id) sftp.sftpDownloadTask = { ...sftp.sftpDownloadTask, cancelling: false };
    updateSftpTransfer(task.id, { cancelling: false });
    say(String(e), 'err');
  }
}
export async function onSftpDragStart(e: DragEvent, r: SftpRow) {
  e.preventDefault(); e.stopPropagation();
  if (sftp.sftpBusy || isSftpDeleting(r.path) || sftp.sftpXfer || sftp.sftpNativeDragging) return;
  const connId = sftp.sftpConnId;
  const id = crypto.randomUUID();
  sftp.sftpSel = r.path;
  addSftpTransfer(id, r.name, 'download', connId, r.path, undefined, 'dragging');
  sftp.sftpDownloadTask = { id, name: r.name, drag: true, started: false, cancelling: false, progress: null };
  sftp.sftpXfer = `拖到本机 · ${r.name}`;
  sftp.sftpNativeDragging = true;
  sftp.fctxMenu = null;
  const onProgress = new Channel<DownloadProgress>();
  onProgress.onmessage = (progress) => {
    if (sftp.sftpDownloadTask?.id === id) sftp.sftpDownloadTask = { ...sftp.sftpDownloadTask, started: true, progress };
    progressSftpTransfer(id, progress);
  };
  const onEvent = new Channel<SftpDragEvent>();
  onEvent.onmessage = (event) => {
    if (sftp.sftpDownloadTask?.id !== id) return;
    if (event.phase === 'dragging') return;
    sftp.sftpNativeDragging = false;
    if (event.phase === 'dropped') {
      sftp.sftpDownloadTask = { ...sftp.sftpDownloadTask, started: true };
      updateSftpTransfer(id, { status: 'running', phase: 'connecting' });
      sftp.sftpXfer = `下载 ${r.name}…`;
      return;
    }
    const cancelling = sftp.sftpDownloadTask.cancelling;
    sftp.sftpXfer = ''; sftp.sftpDownloadTask = null;
    finishSftpTransfer(id, event.phase === 'completed' ? 'completed' : event.phase === 'error' ? 'failed' : 'cancelled', { localPath: event.path, error: event.error });
    if (event.phase === 'completed') say(`已下载到 ${event.path || '目标文件夹'}`);
    else if (event.phase === 'error') say(event.error || '下载失败，请重试', 'err');
    else if (cancelling) say('已取消下载');
  };
  try {
    await invoke('sftp_drag_download', { connId, remote: r.path, directory: r.dir && !r.link, transferId: id, onProgress, onEvent });
  } catch (err) {
    if (sftp.sftpDownloadTask?.id !== id) return;
    sftp.sftpNativeDragging = false; sftp.sftpXfer = ''; sftp.sftpDownloadTask = null;
    finishSftpTransfer(id, 'failed', { error: String(err) });
    say(String(err), 'err');
  }
}
export async function sftpUpload(dir = sftp.sftpPath) {
  if (sftp.sftpBusy || sftp.sftpXfer || sftp.sftpNativeDragging || !dir) return;
  const connId = sftp.sftpConnId;
  sftp.fctxMenu = null;
  sftp.sftpXfer = '选择要上传的文件…';
  let uploaded = 0;
  let failed = false;
  try {
    const picked = await open({ multiple: true, title: '选择要上传的文件' });
    if (!picked) return;
    const paths = Array.isArray(picked) ? picked : [picked];
    for (const local of paths) {
      const name = localFileBasename(local);
      if (!name) throw new Error('本地文件名无效，未上传');
      await uploadSftpFile(connId, dir, name, local);
      uploaded++;
    }
  } catch (e) { failed = true; say(String(e), String(e).startsWith('上传已取消') ? undefined : 'err'); }
  finally {
    sftp.sftpXfer = '';
    if (uploaded && !failed) say(uploaded > 1 ? `已上传 ${uploaded} 个文件` : '已上传');
    await loadDir(dir, true, false, sftp.views[connId]);
  }
}
async function uploadSftpFile(connId: string, dir: string, name: string, local?: string, file?: File) {
  const id = crypto.randomUUID(), remote = sftpJoin(dir, name);
  addSftpTransfer(id, name, 'upload', connId, remote, local);
  sftp.sftpUploadTask = { id, started: false, cancelling: false };
  sftp.sftpXfer = `上传 ${name}…`;
  try {
    if (local) {
      const onProgress = new Channel<DownloadProgress>();
      onProgress.onmessage = progress => {
        if (sftp.sftpUploadTask?.id === id) sftp.sftpUploadTask = { ...sftp.sftpUploadTask, started: true };
        progressSftpTransfer(id, progress);
      };
      const result = await invoke<{ path: string; bytes: number; files: number }>('sftp_upload_entry', { connId, local, remote, transferId: id, onProgress });
      finishSftpTransfer(id, 'completed', { bytes: result.bytes, totalBytes: result.bytes, files: result.files, totalFiles: result.files });
    } else {
      if (!file) throw new Error('未取得本地文件');
      if (file.size > 25 * 1024 * 1024) throw new Error('此拖入方式上限为 25MB；请在「传输」中选择上传文件');
      updateSftpTransfer(id, { phase: 'uploading', totalFiles: 1 });
      const bytes = new Uint8Array(await file.arrayBuffer());
      await invoke('sftp_write', { connId, path: remote, b64: bytesToB64(bytes) });
      // WebView byte uploads do not expose per-chunk progress or cancellation.
      // Only record bytes once the backend confirms a completed write.
      finishSftpTransfer(id, 'completed', { bytes: file.size, totalBytes: file.size, files: 1, totalFiles: 1 });
    }
  } catch (e) {
    finishSftpTransfer(id, String(e).startsWith('上传已取消') ? 'cancelled' : 'failed', { error: String(e) });
    throw e;
  } finally { if (sftp.sftpUploadTask?.id === id) sftp.sftpUploadTask = null; }
}
/** Native local drops stream from verified paths; platforms without the bridge keep the byte fallback. */
async function sftpUploadDropped(files: File[], dir = sftp.sftpPath, connId = sftp.sftpConnId, probe?: LocalDropProbe) {
  if (!files.length || !dir || sftp.sftpXfer || sftp.sftpBusy || sftp.sftpNativeDragging) return;
  let uploaded = 0;
  let failed = false;
  let attempted = false;
  sftp.sftpXfer = '准备上传…';
  try {
    let verifiedPaths: string[] | undefined;
    if (probe) {
      const captured = await probe.capture;
      if (captured) {
        if (captured.count !== files.length || probe.entries.length !== files.length) {
          await invoke('sftp_discard_local_drop', { token: captured.token }).catch(() => {});
          throw new Error('本地拖入项目不匹配，未上传');
        }
        const result = await invoke<{ paths: string[] }>('sftp_consume_local_drop', { token: captured.token, entries: probe.entries });
        if (result.paths.length !== files.length || result.paths.some((path, index) => localFileBasename(path) !== files[index].name)) {
          throw new Error('本地拖入项目不匹配，未上传');
        }
        verifiedPaths = result.paths;
      } else if (probe.entries.some(entry => entry.directory)) {
        throw new Error('无法读取此次拖入的本地文件夹，未上传任何文件');
      }
    }
    for (const [index, file] of files.entries()) {
      const local = verifiedPaths?.[index] ?? (probe ? undefined : (file as File & { path?: string }).path);
      const name = local ? localFileBasename(local) : file.name;
      if (!name || name === '.' || name === '..' || name.includes('/') || name.includes('\0')) throw new Error('本地文件名无效，未继续上传');
      attempted = true;
      await uploadSftpFile(connId, dir, name, local, local ? undefined : file);
      uploaded++;
    }
  } catch (e) {
    failed = true;
    say(String(e), String(e).startsWith('上传已取消') ? undefined : 'err');
  } finally {
    sftp.sftpXfer = '';
    if (uploaded && !failed) say(uploaded > 1 ? `已上传 ${uploaded} 个项目` : '已上传');
    // A cancelled upload can retain partial remote data. Refresh only its
    // original connection, even if the user switched servers during capture.
    if (attempted) await loadDir(dir, true, false, sftp.views[connId]);
  }
}
export function onSftpDragOver(e: DragEvent) {
  if (!e.dataTransfer?.types?.includes('Files') || e.dataTransfer.types.includes('application/x-pilot-conversation')) return;
  e.preventDefault();
  const target = sftpDropTargetAt(e);
  e.dataTransfer.dropEffect = target ? 'copy' : 'none';
  sftp.sftpDropTarget = target;
  sftp.sftpFileOver = !!target;
  if (target) beginSftpLocalDrop();
  else discardSftpLocalDrop();
}
export function onSftpDragLeave(e: DragEvent) {
  const next = e.relatedTarget;
  if (!(next instanceof Node) || !(e.currentTarget as HTMLElement).contains(next)) {
    sftp.sftpFileOver = false; sftp.sftpDropTarget = null;
    discardSftpLocalDrop();
  }
}
export function onSftpDrop(e: DragEvent) {
  const target = sftpDropTargetAt(e);
  const files = Array.from(e.dataTransfer?.files ?? []);
  sftp.sftpFileOver = false; sftp.sftpDropTarget = null;
  if (!e.dataTransfer?.types.includes('Files') || e.dataTransfer.types.includes('application/x-pilot-conversation')) {
    discardSftpLocalDrop(); return;
  }
  e.preventDefault(); e.stopPropagation();
  if (!target || !files.length) { discardSftpLocalDrop(); return; }
  const entries = localDropEntries(e.dataTransfer, files);
  beginSftpLocalDrop(); // Also covers a very quick enter/drop without a dragover.
  const capture = sftp.sftpDropCapture ?? Promise.resolve(null);
  sftp.sftpDropCapture = null; // The accepted drop owns this token until consume.
  void sftpUploadDropped(files, target.remoteDir, target.connId, { capture, entries });
}

export function initSftp() {
  onDestroy(() => { clearTimeout(sftp.sftpHistoryTimer); persistSftpTransfers(true); });
  $effect(() => {
    // Invalidate a hover when its panel, connection or directory goes away.
    void app.view; void app.activeConnId; void workbench.wb.files; void sftp.sftpPath;
    return () => {
      sftp.sftpFileOver = false; sftp.sftpDropTarget = null;
      discardSftpLocalDrop();
    };
  });
  // 换了当前机器：接下来的文件操作默认作用在它的面板上（面板本身由各个窗格的 SftpPanel 建、按需加载）
  $effect(() => {
    const id = app.activeConnId;
    if (app.view !== 'remote' || !app.isSshConn || !id) return;
    sftp.sftpConnId = id;
  });
  $effect(() => {
    if (!sftp.fctxMenu || !sftp.fctxMenuEl) return;
    const { x, y } = fitFileMenu(sftp.fctxMenu.x, sftp.fctxMenu.y, sftp.fctxMenuEl.offsetWidth, sftp.fctxMenuEl.offsetHeight, window.innerWidth, window.innerHeight);
    if (x !== sftp.fctxMenu.x || y !== sftp.fctxMenu.y) sftp.fctxMenu = { ...sftp.fctxMenu, x, y };
  });
  $effect(() => {
    if (!sftp.fctxMenu) return;
    const close = () => (sftp.fctxMenu = null);
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') sftp.fctxMenu = null; };
    // 冒泡阶段：菜单项自己的 onclick 先跑，再由这里收摊。
    window.addEventListener('click', close);
    window.addEventListener('contextmenu', close);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('click', close);
      window.removeEventListener('contextmenu', close);
      window.removeEventListener('keydown', onKey);
    };
  });
  $effect(() => {
    if (sftp.fileRename && sftp.fileRename.connId !== sftp.sftpConnId) sftp.fileRename = null;
  });
}
