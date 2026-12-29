// HapCD 视频嗅探 — background service worker
// 只监听，不拦截、不改请求：看到 .m3u8/.mpd/.mp4/.m4s/.ts 就记下来，
// 等用户在 popup 里点下载，才 POST 到本机 hapcd serve（127.0.0.1:8472）。
// YouTube 视频页面：油管的 videoplayback 链接没有 .mp4 这类后缀，抓不到流，
// 打开 watch/shorts/live 页面只把页面地址作为嗅探候选上报（explicit 不带），
// HapCD 只记进候选列表、绝不自动建任务；用户在 popup 点「下载当前页面视频」
// 或点页面内按钮时才 explicit=true 真正下载（0.16.3 修自动下载 bug）。

const MEDIA_RE = /\.(m3u8|mpd|mp4|m4s|m4v|m4a|ts)(\?|#|$)/i;
const YT_PAGE_RE = /^(?:https?:\/\/)?(?:www\.|m\.)?(?:youtube\.com\/(?:watch|shorts|live)|youtu\.be\/)/i;
const SERVER = "http://127.0.0.1:8472";

function isYouTubePage(url) {
  return YT_PAGE_RE.test(url || "");
}

async function remember(tabId, url) {
  if (!tabId || tabId < 0) return;
  const key = `tab_${tabId}`;
  const data = await chrome.storage.local.get(key);
  const list = data[key] || [];
  if (!list.some((e) => e.url === url)) {
    list.push({ url, time: Date.now() });
    // 一个标签页最多留 50 条
    await chrome.storage.local.set({ [key]: list.slice(-50) });
  }
}

chrome.webRequest.onBeforeRequest.addListener(
  (details) => {
    if (MEDIA_RE.test(details.url)) {
      remember(details.tabId, details.url);
    }
  },
  { urls: ["http://*/*", "https://*/*"] }
);

// 标签页关掉就清掉它的记录
chrome.tabs.onRemoved.addListener((tabId) => {
  chrome.storage.local.remove(`tab_${tabId}`);
});

// 打开油管视频页面只上报候选（不带 explicit，serve 只记列表不建任务），
// 同时记进本标签页候选，popup 里能看到。点下载才真正下。
// 本地服务没开就静静失败，等用户在 hapcd 里点启动嗅探服务。
chrome.tabs.onUpdated.addListener(async (tabId, changeInfo, tab) => {
  // 打开/导航/标题变化都只上报候选（不带 explicit/source），绝不建任务；
  // 标题后到时靠 changeInfo.title 把候选标题从占位刷成真标题。
  if (!tab.url || !isYouTubePage(tab.url)) return;
  if (changeInfo.status !== "complete" && !changeInfo.title) return;
  remember(tabId, tab.url);
  try {
    await fetch(`${SERVER}/sniff`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ url: tab.url, title: tab.title || null, kind: "yt" }),
    });
  } catch (e) {
    // ignore：服务没开
  }
});

// 发给本机 HapCD serve 下载：popup / 页面按钮 / 右键菜单共用，都是用户明确
// 点了下载，所以 explicit=true；kind "yt" = 视频页面，走 yt-dlp 解析
async function sendToRdl(url, title, kind, source) {
  // source 标明点击入口（popup/page_button/context_menu），
  // serve 只认这三种明确点击；没 source 的 explicit 一律降候选。
  const body = { url, title: title || null, explicit: true, source: source || null };
  if (kind) body.kind = kind;
  const res = await fetch(`${SERVER}/sniff`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(5000),
  });
  const j = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(j.status || `本地服务拒绝（HTTP ${res.status}）`);
  return j;
}

// 右键点任意链接 → 用 HapCD 下载这个链接（不用先打开 popup）
chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({
    id: "hapcd-download-link",
    title: "用 HapCD 下载这个链接",
    contexts: ["link"],
  });
});

chrome.contextMenus.onClicked.addListener(async (info) => {
  if (info.menuItemId !== "hapcd-download-link" || !info.linkUrl) return;
  try {
    const j = await sendToRdl(info.linkUrl, null, null, "context_menu");
    chrome.notifications.create({
      type: "basic",
      iconUrl: "icon.png",
      title: "HapCD",
      message: j.created ? "已发给 HapCD 开始下载（文件存 ~/Downloads）" : j.status || "未建任务",
    });
  } catch (e) {
    chrome.notifications.create({
      type: "basic",
      iconUrl: "icon.png",
      title: "HapCD 没连上",
      message: "先在终端跑 hapcd serve，再点右键下载",
    });
  }
});

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg.action === "send") {
    sendToRdl(msg.url, msg.title || null, msg.kind || null, msg.source || null)
      .then((j) =>
        // created=false = 只记候选没建任务（如旧扩展被降级），
        // 必须把 status 原样带回 popup 显示，不许报「已发送 #0」
        sendResponse({ ok: j.created === true, id: j.id, status: j.status, version: j.version })
      )
      .catch((e) => sendResponse({ ok: false, error: String(e) }));
    return true; // 异步回
  }
  if (msg.action === "ping") {
    fetch(`${SERVER}/`)
      .then((r) => r.json())
      .then((j) => sendResponse({ ok: true, version: j.version || null }))
      .catch(() => sendResponse({ ok: false }));
    return true;
  }
});
