// popup：列出当前标签页抓到的视频链接，点下载就发给本机 HapCD。
// 当前页是 YouTube 视频页时，上面多一个“下载当前页面视频”按钮
// （油管的流地址没有 .mp4 后缀，抓不到，直接把页面地址发过去走 yt-dlp 解析）。
const statusEl = document.getElementById("status");
const listEl = document.getElementById("list");
const ytBtn = document.getElementById("yt");

const YT_PAGE_RE = /^(?:https?:\/\/)?(?:www\.|m\.)?(?:youtube\.com\/(?:watch|shorts|live)|youtu\.be\/)/i;

function isYouTubePage(url) {
  return YT_PAGE_RE.test(url || "");
}

function kindOf(url) {
  const u = url.split("?")[0].toLowerCase();
  if (u.endsWith(".m3u8")) return "HLS";
  if (u.endsWith(".mpd")) return "DASH";
  if (u.endsWith(".mp4")) return "MP4";
  if (u.endsWith(".ts")) return "TS 分片";
  return "媒体";
}

async function refresh() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  const ping = await chrome.runtime.sendMessage({ action: "ping" });
  if (!ping.ok) {
    statusEl.textContent = "没连上本地服务：先在终端跑 hapcd serve，再刷新这个页面。";
    statusEl.className = "bad";
  } else {
    const extVer = chrome.runtime.getManifest().version;
    if (ping.version && ping.version !== extVer) {
      statusEl.textContent = `本地服务已连接（HapCD ${ping.version}），但扩展还是 ${extVer}：请在 chrome://extensions 重新加载扩展，下载才拉得起来。`;
      statusEl.className = "bad";
    } else {
      statusEl.textContent = "本地服务已连接。";
      statusEl.className = "";
    }
  }
  // YouTube 视频页：显示“下载当前页面视频”按钮
  if (isYouTubePage(tab.url)) {
    ytBtn.style.display = "";
    ytBtn.disabled = false;
    ytBtn.textContent = "下载当前页面视频";
    ytBtn.onclick = async () => {
      ytBtn.disabled = true;
      ytBtn.textContent = "已发送…";
      const r = await chrome.runtime.sendMessage({
        action: "send",
        url: tab.url,
        title: tab.title || null,
        kind: "yt",
        source: "popup",
      });
      ytBtn.textContent = r.ok
        ? `已发送 #${r.id}（${r.status || "排队"}）`
        : r.status || `失败：${r.error || "未知"}`;
      ytBtn.disabled = r.ok;
    };
  } else {
    ytBtn.style.display = "none";
  }
  const key = `tab_${tab.id}`;
  const data = await chrome.storage.local.get(key);
  const items = (data[key] || []).slice().reverse();
  listEl.innerHTML = "";
  if (items.length === 0) {
    listEl.textContent = "这个页面还没抓到视频。播一下视频再打开。";
    return;
  }
  for (const it of items) {
    const div = document.createElement("div");
    div.className = "item";
    const url = document.createElement("div");
    url.className = "url";
    url.textContent = it.url;
    const row = document.createElement("div");
    row.className = "row";
    const kind = document.createElement("span");
    kind.className = "kind";
    kind.textContent = `${kindOf(it.url)} · ${new Date(it.time).toLocaleTimeString()}`;
    const btn = document.createElement("button");
    btn.textContent = "下载";
    btn.onclick = async () => {
      btn.disabled = true;
      btn.textContent = "已发送…";
      const r = await chrome.runtime.sendMessage({
        action: "send",
        url: it.url,
        title: tab.title || null,
        source: "popup",
      });
      btn.textContent = r.ok
        ? `已发送 #${r.id}（${r.status || "排队"}）`
        : r.status || `失败：${r.error || "未知"}`;
      btn.disabled = r.ok;
    };
    row.appendChild(kind);
    row.appendChild(btn);
    div.appendChild(url);
    div.appendChild(row);
    listEl.appendChild(div);
  }
}

document.getElementById("all").onclick = async () => {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  const data = await chrome.storage.local.get(`tab_${tab.id}`);
  const items = data[`tab_${tab.id}`] || [];
  if (items.length === 0) {
    statusEl.textContent = "这个页面还没抓到可发送的链接；YouTube 页点上面「下载当前页面视频」。";
    return;
  }
  for (const it of items) {
    await chrome.runtime.sendMessage({ action: "send", url: it.url, title: tab.title || null, source: "popup" });
  }
  refresh();
};

refresh();
