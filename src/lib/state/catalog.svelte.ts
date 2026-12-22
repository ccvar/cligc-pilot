import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import bundled from '../models.json';
import { setCatalogEfforts } from '../apiReasoning';

/** 模型清单（判断和更新都在 Rust 的 model_catalog.rs）：Claude＝models.json（自带 / 在线），Codex、Grok＝它们本机的清单 */
export interface ClaudeModel { id: string; label: string; sub: string; fast?: boolean; ctx?: number; api_efforts?: string[] }
export interface LocalModel { id: string; label: string; sub: string; efforts: string[]; ctx: number }

class CatalogState {
  claude = $state.raw<ClaudeModel[]>(bundled.claude);
  codex = $state.raw<LocalModel[]>([]);
  grok = $state.raw<LocalModel[]>([]);
  /** 读到过一次：在这之前，存着的新型号不能当成「不存在」重置掉 */
  loaded = $state(false);
}
export const catalog = new CatalogState();

let last = '';
export async function refreshCatalog() {
  try {
    const got = await invoke<{ claude: ClaudeModel[]; codex: LocalModel[]; grok: LocalModel[] }>('model_lists');
    const text = JSON.stringify(got);
    if (text !== last) {
      last = text;
      setCatalogEfforts(got.claude);
      catalog.claude = got.claude; catalog.codex = got.codex; catalog.grok = got.grok;
    }
    catalog.loaded = true;
  } catch { /* 读不到就用自带的 */ }
}
export function initCatalog() {
  $effect(() => {
    void refreshCatalog();
    const un = listen('models-changed', () => void refreshCatalog());
    return () => { void un.then((f) => f()); };
  });
}
