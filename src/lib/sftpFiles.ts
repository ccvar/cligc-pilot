/** Keep file extensions when choosing a non-destructive duplicate name. */
export function copyTargetName(name: string, dir: boolean, taken: Set<string>): string {
  if (!taken.has(name)) return name;
  let stem = name;
  let ext = '';
  if (!dir) {
    const dot = name.lastIndexOf('.');
    if (dot > 0) { stem = name.slice(0, dot); ext = name.slice(dot); }
  }
  for (let i = 1; ; i++) {
    const candidate = `${stem} 副本${i === 1 ? '' : ` ${i}`}${ext}`;
    if (!taken.has(candidate)) return candidate;
  }
}

export function fitFileMenu(x: number, y: number, width: number, height: number, viewportWidth: number, viewportHeight: number) {
  return {
    x: Math.max(8, Math.min(x, viewportWidth - width - 8)),
    y: Math.max(8, Math.min(y, viewportHeight - height - 8)),
  };
}

/** Shift ranges use visible tree order, including expanded descendants. */
export function selectSftpPaths(paths: string[], selected: Set<string>, anchor: string, path: string,
  event: Pick<MouseEvent, 'ctrlKey' | 'metaKey' | 'shiftKey'>) {
  const additive = event.ctrlKey || event.metaKey;
  const next = additive ? new Set(selected) : new Set<string>();
  const from = paths.indexOf(anchor), to = paths.indexOf(path);
  if (event.shiftKey && from >= 0 && to >= 0) {
    for (const p of paths.slice(Math.min(from, to), Math.max(from, to) + 1)) next.add(p);
    return { selected: next, anchor };
  }
  if (next.has(path)) next.delete(path);
  else next.add(path);
  return { selected: next, anchor: path };
}

/** Copying or removing a directory already includes its children. Never follow a link. */
export function sftpSelectionRoots<T extends { path: string; dir: boolean; link: boolean }>(rows: T[]) {
  const dirs = new Set(rows.filter(r => r.dir && !r.link).map(r => r.path));
  return rows.filter(({ path }) => {
    for (let i = path.lastIndexOf('/'); i > 0; i = path.lastIndexOf('/', i - 1)) {
      if (dirs.has(path.slice(0, i))) return false;
    }
    return true;
  });
}
