// AI 带来的访问：GA4 的来源（chatgpt.com、l.meta.ai…）→ 产品名。算哪些来源由后端 site_data::AI_SOURCES 决定
const NAMES: [string, string][] = [['chatgpt', 'ChatGPT'], ['openai', 'ChatGPT'], ['perplexity', 'Perplexity'], ['gemini', 'Gemini'], ['bard', 'Gemini'], ['copilot', 'Copilot'], ['claude', 'Claude'], ['deepseek', 'DeepSeek'], ['kimi', 'Kimi'], ['moonshot', 'Kimi'], ['doubao', '豆包'], ['yuanbao', '元宝'], ['tongyi', '通义千问'], ['qianwen', '通义千问'], ['wenxin', '文心'], ['yiyan', '文心'], ['aisearch.sogou', '搜狗 AI'], ['metaso', '秘塔'], ['grok', 'Grok'], ['poe', 'Poe'], ['you.com', 'You.com'], ['phind', 'Phind'], ['meta.ai', 'Meta AI'], ['mistral', 'Mistral']];
export const aiName = (src: string) => NAMES.find(([k]) => src.toLowerCase().includes(k))?.[1] ?? src;
/** 同一家的几个来源合在一起，多的在前 */
export function aiByName(sources: [string, number][]): [string, number][] {
  const m = new Map<string, number>();
  for (const [s, v] of sources) m.set(aiName(s), (m.get(aiName(s)) ?? 0) + v);
  return [...m].sort((a, b) => b[1] - a[1]);
}
