// 云记事 Windows 端前端
// 笔迹格式 v2（与鸿蒙端一致）：
// {format:'harmonynote-ink',version:2,canvasW,canvasH,strokes:[...],
//  pages:[{w,h,strokes:[{color,width,points:[[x,y,p,t]...]}]}]}
// canvasW/H/strokes 为第 1 页镜像，兼容旧版本；旧文件没有 pages 时自动按单页解析。
"use strict";

const API = "http://127.0.0.1:8787";
const $ = (id) => document.getElementById(id);
const TYPE_LABEL = ["文字", "手写", "图片", "语音"];
const TYPE_ICON = ["📝", "✍️", "🖼️", "🎙️"];
const MAX_MEDIA_BYTES = 32 * 1024 * 1024; // 单条媒体上限 32MB，避免误选超大文件

const state = {
  dir: "",
  notes: [],
  active: null,
  tab: "notes", // notes / groups / history / trash / huawei / about（笔迹缩放用的 state.view 不能占用）
  sourceFilter: "all", // all / local / huawei-cloud
  cloudFoldOpen: false, // 「未分组」里的云端内容默认折叠
  trash: false,
  batch: false,
  sel: [],
  groups: [],
  inkDoc: null,
  inkPage: 0,
  textPages: [""],
  textPage: 0,
  view: { s: 1, ox: 0, oy: 0 },
  sig: "",
  openSeq: 0,
  textDirty: false,
  mediaDirty: false,
  menuId: null,
  modalOk: null,
  modalHasInput: false,
  mediaPick: null,      // { kind:'image'|'audio', mode:'new'|'replace', id?, ext? }
  rec: { active: false, rec: null, chunks: [], timer: 0, start: 0, stream: null }
};

// 打开笔记时的内容快照：只读查看不得改写 updatedAt / version 导致列表排序被顶乱
let loadedTextSnap = "";
let loadedMediaSnap = "";
let loadedInkSnap = "";

// ---------------- 操作记录（与鸿蒙端同一数据结构，随笔记文件互通） ----------------

const ACT_LABEL = {
  create: "新建", edit: "修改", move: "移动", copy: "复制",
  trash: "删除", restore: "恢复", purge: "彻底删除"
};

/** 高频 edit 合并：同设备、同类型、10 分钟内只刷新时间 */
function pushHist(note, act, detail) {
  const hist = Array.isArray(note.history) ? note.history.slice(0) : [];
  const now = Date.now();
  const last = hist.length ? hist[hist.length - 1] : null;
  if (last && last.act === act && last.dev === "windows-pc" && now - last.t < 600000) {
    hist[hist.length - 1] = { t: now, act: act, detail: detail, dev: "windows-pc" };
  } else {
    hist.push({ t: now, act: act, detail: detail, dev: "windows-pc" });
    if (hist.length > 50) hist.splice(0, hist.length - 50);
  }
  note.history = hist;
}

async function readGroupsFile() {
  try {
    const gf = await readJson("_groups.json");
    return Array.isArray(gf.groups) ? gf.groups.filter(g => g) : [];
  } catch (e) {
    return [];
  }
}

async function writeGroupsFile(list) {
  try {
    await writeJson("_groups.json", { groups: list });
  } catch (e) { /* 服务未起时忽略 */ }
}

async function appendGlobalLog(entry) {
  let list = [];
  try {
    const r = await readJson("_history.json");
    if (Array.isArray(r)) list = r;
  } catch (e) { /* 不存在则新建 */ }
  list.push(entry);
  if (list.length > 200) list.splice(0, list.length - 200);
  try {
    await writeJson("_history.json", list);
  } catch (e) { /* 忽略 */ }
}

async function loadGroups() {
  const fromFile = await readGroupsFile();
  const set = new Set(fromFile);
  for (const n of state.notes) {
    if (n.group) set.add(n.group);
  }
  state.groups = Array.from(set);
}

// ---------------- 文件访问（全部走本地 HTTP 服务） ----------------

async function readJson(name) {
  const r = await fetch(`${API}/api/files/${encodeURIComponent(name)}`, { cache: "no-store" });
  if (!r.ok) throw new Error(`HTTP ${r.status}`);
  return JSON.parse(await r.text());
}

async function writeJson(name, obj) {
  const r = await fetch(`${API}/api/files/${encodeURIComponent(name)}`, {
    method: "PUT",
    headers: { "Content-Type": "application/octet-stream" },
    body: JSON.stringify(obj)
  });
  if (!r.ok) throw new Error(`HTTP ${r.status}`);
}

async function deleteRemote(name) {
  try {
    await fetch(`${API}/api/files/${encodeURIComponent(name)}`, { method: "DELETE" });
  } catch (e) { /* 文件不存在也无所谓 */ }
}

async function readBin(name) {
  const r = await fetch(`${API}/api/files/${encodeURIComponent(name)}`, { cache: "no-store" });
  if (!r.ok) throw new Error(`HTTP ${r.status}`);
  return new Uint8Array(await r.arrayBuffer());
}

async function writeBin(name, bytes) {
  const r = await fetch(`${API}/api/files/${encodeURIComponent(name)}`, {
    method: "PUT",
    headers: { "Content-Type": "application/octet-stream" },
    body: bytes
  });
  if (!r.ok) throw new Error(`HTTP ${r.status}`);
}

function fileExt(file, kind) {
  const raw = (file.name || "").split(".").pop().toLowerCase();
  const allow = kind === "image"
    ? ["jpg", "jpeg", "png", "gif", "webp", "bmp"]
    : ["webm", "m4a", "wav", "mp3", "ogg", "aac"];
  if (allow.indexOf(raw) >= 0) return raw === "jpeg" ? "jpg" : raw;
  const mime = (file.type || "").toLowerCase();
  if (mime.includes("png")) return "png";
  if (mime.includes("gif")) return "gif";
  if (mime.includes("webp")) return "webp";
  if (mime.includes("wav")) return "wav";
  if (mime.includes("mp3")) return "mp3";
  if (mime.includes("mp4") || mime.includes("m4a")) return "m4a";
  return kind === "image" ? "jpg" : "webm";
}

function readFileBytes(file) {
  return new Promise((resolve, reject) => {
    const fr = new FileReader();
    fr.onload = () => resolve(new Uint8Array(fr.result));
    fr.onerror = () => reject(new Error("读取文件失败"));
    fr.readAsArrayBuffer(file);
  });
}

function noteIcon(n) {
  return TYPE_ICON[n && n.type] || TYPE_ICON[0];
}

function noteTypeLabel(n) {
  return TYPE_LABEL[n && n.type] || "文字";
}

// ---------------- 列表 ----------------

async function scanNotes() {
  let notes = [];
  let err = "";
  try {
    notes = await window.__TAURI__.core.invoke("list_notes");
  } catch (e) {
    err = e && e.message ? e.message : String(e);
  }
  state.notes = Array.isArray(notes) ? notes : [];
  await loadGroups();

  const activeNotes = state.notes.filter(n => !n.deleted);
  const active = activeNotes.length;
  const trash = state.notes.filter(n => n.deleted).length;
  $("cnt-notes").textContent = active;
  $("cnt-trash").textContent = trash;
  $("cnt-local").textContent = activeNotes.filter(n => !noteIsCloud(n)).length;
  $("cnt-cloud").textContent = activeNotes.filter(noteIsCloud).length;

  // 选中项被彻底删除时收起编辑区
  if (state.active && !state.notes.some(n => n.id === state.active)) {
    closeEditors();
  }

  const sig = `${state.sourceFilter}|` + state.notes
    .map(n => `${n.id}:${n.version || 0}:${n.deleted ? 1 : 0}:${n.title || ""}:${n.group || ""}:${n.type || 0}:${n.mediaPath || ""}`)
    .sort()
    .join("|");
  if (sig !== state.sig || state.tab === "history") {
    state.sig = sig;
    renderList();
  }
  if (err) $("srv-info").textContent = "读取失败：" + err;
}

function renderList() {
  const ul = $("note-list");
  ul.innerHTML = "";

  // 历史视图：主区显示记录，侧栏列表隐藏
  if (state.tab === "history") {
    $("empty").classList.add("hidden");
    $("historyview").classList.remove("hidden");
    renderHistory();
    return;
  }
  $("historyview").classList.add("hidden");
  if (state.tab !== "about") $("aboutview").classList.add("hidden");
  if (state.tab === "huawei" || state.tab === "about") {
    $("empty").classList.add("hidden");
    $("note-list").innerHTML = "";
    return;
  }
  if (!state.active && state.tab !== "groups") {
    $("empty").classList.remove("hidden");
  }

  const list = state.notes
    .filter(n => state.tab === "trash" ? n.deleted : !n.deleted)
    .filter(n => state.sourceFilter === "all"
      || noteIsCloud(n) === (state.sourceFilter === "huawei-cloud"))
    .sort((a, b) => (b.updatedAt || 0) - (a.updatedAt || 0));

  if (state.tab === "groups") {
    renderGroupedList(ul, list);
    return;
  }

  if (list.length === 0) {
    const li = document.createElement("li");
    li.className = "empty-li";
    li.innerHTML = state.tab === "trash"
      ? "回收站是空的<br><span>删除的笔记会先放在这里</span>"
      : "还没有笔记<br><span>点左下角新建，或手机「同步到电脑」</span>";
    ul.appendChild(li);
    return;
  }

  for (const n of list) {
    ul.appendChild(makeNoteItem(n));
  }
}

/** 区分来源：华为云下行 vs 云记事本机/手机自建 */
function noteIsCloud(n) {
  return (n.source || (n.deviceId === "huawei-cloud" ? "huawei-cloud" : "local")) === "huawei-cloud";
}

/** 跳转到 cloud.huawei.com 官方网页核对云端内容（仅打开官网，不传任何凭据） */
async function openHwCloudVerify() {
  try {
    await window.__TAURI__.core.invoke("open_external_url", { url: "https://cloud.huawei.com/#/home" });
  } catch (e) {
    alert("打开华为云网页失败：" + (e && e.message ? e.message : e));
  }
}

/** 生成一条笔记列表项（复选框按批量模式显隐） */
function makeNoteItem(n) {
  const li = document.createElement("li");
  li.dataset.id = n.id;
  li.dataset.source = noteIsCloud(n) ? "huawei-cloud" : "local";
  if (n.id === state.active) li.classList.add("active");
  const srcTag = noteIsCloud(n)
    ? '<span class="src-tag cloud">☁ 华为云</span>'
    : '<span class="src-tag local">💻 本机</span>';
  li.innerHTML = `
    <input type="checkbox" class="pick ${state.batch ? "" : "hidden"}" ${state.sel.indexOf(n.id) >= 0 ? "checked" : ""}>
    <div class="li-main">
      <div class="ico">${noteIcon(n)}</div>
      <div class="txt">
        <div class="t">${esc(n.title || "未命名")}</div>
        <div class="m">${srcTag}${noteTypeLabel(n)}${n.group ? " · " + esc(n.group) : ""} · ${fmt(n.updatedAt)}${n.deleted ? " · 已删除" : ""}</div>
      </div>
    </div>
    <button class="more" title="更多操作">⋯</button>`;
  // 点击统一由 #note-list 事件委托处理，避免 3 秒定时扫描重建列表时吞掉点击
  return li;
}

/** 只更新列表选中态，不重建 DOM（避免点击瞬间列表被替换） */
function updateActiveClass() {
  $("note-list").querySelectorAll("li[data-id]").forEach(li => {
    li.classList.toggle("active", li.dataset.id === state.active);
  });
}

/** 分组视图：未分组 + 各组聚簇展示；「未分组」里的云端内容默认折叠 */
function renderGroupedList(ul, list) {
  const buckets = [["未分组", list.filter(n => !n.group)]];
  for (const g of state.groups) {
    buckets.push([g, list.filter(n => n.group === g)]);
  }
  let shown = 0;
  for (const [g, items] of buckets) {
    const head = document.createElement("li");
    head.className = "group-head";
    const cloud = g === "未分组" && state.sourceFilter === "all"
      ? items.filter(noteIsCloud) : [];
    const local = cloud.length > 0 ? items.filter(n => !noteIsCloud(n)) : items;
    head.innerHTML = `<span class="g-ico">${g === "未分组" ? "📂" : "📁"}</span> ${esc(g)} <span class="badge">${items.length}</span>`
      + (cloud.length > 0
        ? `<span class="sub">本机 ${local.length} · 云端 ${cloud.length}（默认折叠）</span>` : "");
    ul.appendChild(head);
    for (const n of local) {
      ul.appendChild(makeNoteItem(n));
      shown++;
    }
    if (cloud.length > 0) {
      const fold = document.createElement("li");
      fold.className = "group-head fold-head";
      fold.innerHTML = `<span class="g-ico">${state.cloudFoldOpen ? "▾" : "▸"}</span> ☁ 华为云未分组内容`
        + ` <span class="badge">${cloud.length}</span>`
        + `<span class="fold-tip">${state.cloudFoldOpen ? "点击收起" : "默认折叠，点击展开"}</span>`;
      fold.onclick = () => {
        state.cloudFoldOpen = !state.cloudFoldOpen;
        renderList();
      };
      ul.appendChild(fold);
      if (state.cloudFoldOpen) {
        for (const n of cloud) {
          ul.appendChild(makeNoteItem(n));
          shown++;
        }
      }
    }
    if (items.length === 0) {
      const li = document.createElement("li");
      li.className = "empty-li";
      li.innerHTML = "<span>空分组 · 在笔记的 ⋯ 菜单里「移动 / 复制到分组」</span>";
      ul.appendChild(li);
    }
  }
  if (shown === 0 && state.notes.length === 0) {
    const li = document.createElement("li");
    li.className = "empty-li";
    li.innerHTML = "还没有笔记<br><span>点左下角新建，或手机「同步到电脑」</span>";
    ul.appendChild(li);
  }
}

/** 历史视图（主区）：全部笔记内嵌记录 + 全局日志，按时间倒序 */
function renderHistory() {
  const ul = $("hist-list");
  ul.innerHTML = "";
  const all = [];
  for (const n of state.notes) {
    if (Array.isArray(n.history)) {
      for (const e of n.history) all.push(e);
    }
  }
  // 全局日志（彻底删除等文件已不存在的事件）在主区异步补齐
  fetch(`${API}/api/files/${encodeURIComponent("_history.json")}`, { cache: "no-store" })
    .then(r => r.ok ? r.json() : [])
    .then(g => {
      if (Array.isArray(g)) {
        for (const e of g) {
          if (!all.some(x => x.t === e.t && x.act === e.act && x.detail === e.detail)) all.push(e);
        }
      }
      all.sort((a, b) => b.t - a.t);
      for (const e of all.slice(0, 200)) {
        const li = document.createElement("li");
        li.className = "hist-item";
        li.innerHTML = `
          <span class="act ${esc(e.act)}">${ACT_LABEL[e.act] || esc(e.act)}</span>
          <div class="h-txt">
            <div class="d">${esc(e.detail || "")}</div>
            <div class="m">${fmtFull(e.t)} · ${e.dev === "windows-pc" ? "本机" : esc(e.dev || "-")}</div>
          </div>`;
        ul.appendChild(li);
      }
      if (all.length === 0) {
        ul.innerHTML = '<li class="empty-li"><span>还没有操作记录</span></li>';
      }
    })
    .catch(() => { });
}

function fmtFull(t) {
  if (!t) return "-";
  const d = new Date(t);
  return `${d.getMonth() + 1}/${d.getDate()} ${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}:${String(d.getSeconds()).padStart(2, "0")}`;
}

function toggleSel(id) {
  const i = state.sel.indexOf(id);
  if (i >= 0) state.sel.splice(i, 1);
  else state.sel.push(id);
  const b = $("btn-batch-del");
  b.textContent = `删除所选 (${state.sel.length})`;
  b.classList.toggle("hidden", !state.batch || state.sel.length === 0);
}

function esc(s) {
  const d = document.createElement("div");
  d.textContent = s == null ? "" : String(s);
  return d.innerHTML;
}

function uuid() {
  if (window.crypto && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return "xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx".replace(/[xy]/g, (c) => {
    const r = Math.random() * 16 | 0;
    return (c === "x" ? r : (r & 0x3 | 0x8)).toString(16);
  });
}

function fmt(t) {
  if (!t) return "-";
  const d = new Date(t);
  return `${d.getMonth() + 1}月${d.getDate()}日 ${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
}

// ---------------- 打开笔记 ----------------

function markDirty(kind) {
  if (kind === "text") {
    state.textDirty = true;
    $("ed-dirty").textContent = "● 未保存";
  } else {
    state.mediaDirty = true;
    $("mv-dirty").textContent = "● 未保存";
  }
}

function clearDirty(kind) {
  if (kind === "text") {
    state.textDirty = false;
    $("ed-dirty").textContent = "";
  } else {
    state.mediaDirty = false;
    $("mv-dirty").textContent = "";
  }
}

/** 切换笔记或视图前兜底保存未提交的编辑，避免丢数据 */
async function flushPendingSave() {
  if (state.textDirty && !$("editor").classList.contains("hidden")) {
    await saveText();
  } else if (state.mediaDirty && !$("mediaview").classList.contains("hidden")) {
    await saveMedia();
  }
}

/** 离开图片/语音页时停止音频，避免切走后仍在后台播放 */
function stopMediaPlayback() {
  const aud = $("mv-stage").querySelector("audio");
  if (aud) {
    try { aud.pause(); aud.removeAttribute("src"); aud.load(); } catch (e) { /* 忽略 */ }
  }
}

async function openNote(id) {
  if (id !== state.active) await flushPendingSave();
  stopMediaPlayback();
  const meta = state.notes.find(n => n.id === id);
  if (!meta) return;
  state.active = id;
  hideMenu();
  // 切换笔记时先隐藏所有视图，避免上一条的图片/语音面板残留在下方
  ["empty", "historyview", "editor", "inkview", "mediaview", "huaweiview"]
    .forEach(v => $(v).classList.add("hidden"));
  updateActiveClass();
  if (meta.type === 1) {
    await openInk(meta);
  } else if (meta.type === 2 || meta.type === 3) {
    await openMedia(meta);
  } else {
    await openText(meta);
  }
}

/** 图片 / 语音笔记查看与附言编辑 */
function fmtSec(s) {
  if (!isFinite(s) || s < 0) return "00:00";
  const m = Math.floor(s / 60);
  const sec = Math.floor(s % 60);
  return `${String(m).padStart(2, "0")}:${String(sec).padStart(2, "0")}`;
}

async function openMedia(meta) {
  const seq = ++state.openSeq;
  ["empty", "historyview", "editor", "inkview", "huaweiview"]
    .forEach(v => $(v).classList.add("hidden"));
  $("mediaview").classList.remove("hidden");

  let d = meta;
  let err = "";
  try {
    const full = await readJson(`${meta.id}.json`);
    if (full) d = full;
  } catch (e) {
    err = e.message;
  }
  if (seq !== state.openSeq) return;
  $("mv-title").value = d.title || "";
  $("mv-caption").value = d.caption || d.content || "";
  loadedMediaSnap = JSON.stringify([$("mv-title").value.trim() || "未命名", $("mv-caption").value]);
  clearDirty("media");
  $("mv-meta").textContent = err
    ? `读取失败：${err}`
    : `更新于 ${fmt(d.updatedAt)} · v${d.version || 1} · 来源 ${d.deviceId || "-"}`;

  const stage = $("mv-stage");
  stage.innerHTML = "";
  const isAudio = d.type === 3;
  $("mediaview").classList.toggle("audio-mode", isAudio);
  const linkBar = $("mv-link");
  linkBar.classList.add("hidden");
  linkBar.innerHTML = "";
  const body = d.caption || d.content || "";
  const urlMatch = body.match(/https?:\/\/[^\s<>"']+/);
  if (urlMatch) {
    const link = urlMatch[0].replace(/[.,，。；;]+$/, "");
    const a = document.createElement("a");
    a.href = link;
    a.textContent = `🔗 ${link}`;
    a.onclick = (e) => {
      e.preventDefault();
      if (window.__TAURI__ && window.__TAURI__.core) {
        window.__TAURI__.core.invoke("open_external_url", { url: link })
          .catch(err => alert("打开链接失败：" + err.message));
      } else {
        window.open(link, "_blank");
      }
    };
    linkBar.appendChild(a);
    linkBar.classList.remove("hidden");
  }
  const mp = d.mediaPath || "";
  if (mp) {
    const url = `${API}/api/files/${encodeURIComponent(mp)}?v=${d.version || 1}`;
    if (d.type === 2) {
      const img = document.createElement("img");
      img.src = url;
      img.alt = d.title || "图片笔记";
      img.onerror = () => {
        stage.innerHTML = '<div class="media-file"><span>🖼️</span><span>媒体文件读取失败，可能尚未同步到本机</span></div>';
      };
      stage.appendChild(img);
    } else {
      // 自绘紧凑播放器：WebView2 原生 audio 控件会缩成极小条且无完整播放按钮
      const card = document.createElement("div");
      card.className = "audio-card";
      const top = document.createElement("div");
      top.className = "audio-top";
      const label = document.createElement("span");
      label.textContent = "🎙️ 语音记录";
      const dur = document.createElement("span");
      dur.className = "audio-dur";
      dur.textContent = d.durationMs ? `${Math.round(d.durationMs / 1000)} 秒` : "";
      top.append(label, dur);
      const row = document.createElement("div");
      row.className = "audio-row";
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "audio-play primary";
      btn.textContent = "▶ 播放";
      const seek = document.createElement("input");
      seek.type = "range";
      seek.className = "audio-seek";
      seek.min = "0";
      seek.max = "100";
      seek.step = "0.1";
      seek.value = "0";
      const time = document.createElement("span");
      time.className = "audio-time";
      time.textContent = "00:00 / 00:00";
      const audio = document.createElement("audio");
      audio.preload = "metadata";
      audio.src = url;
      audio.addEventListener("loadedmetadata", () => {
        time.textContent = `${fmtSec(audio.currentTime)} / ${fmtSec(audio.duration)}`;
      });
      audio.addEventListener("timeupdate", () => {
        time.textContent = `${fmtSec(audio.currentTime)} / ${fmtSec(audio.duration)}`;
        if (audio.duration > 0) seek.value = String(audio.currentTime / audio.duration * 100);
      });
      audio.addEventListener("play", () => { btn.textContent = "⏸ 暂停"; });
      audio.addEventListener("pause", () => { btn.textContent = "▶ 播放"; });
      audio.addEventListener("ended", () => {
        btn.textContent = "▶ 播放";
        seek.value = "0";
      });
      audio.addEventListener("error", () => {
        btn.disabled = true;
        dur.textContent = "音频读取失败";
      });
      btn.addEventListener("click", () => {
        if (audio.paused) {
          audio.play().catch(e => { dur.textContent = "播放失败：" + e.message; });
        } else {
          audio.pause();
        }
      });
      seek.addEventListener("input", () => {
        if (audio.duration > 0) audio.currentTime = Number(seek.value) / 100 * audio.duration;
      });
      row.append(btn, seek, time);
      card.append(top, row, audio);
      stage.appendChild(card);
    }
  } else {
    stage.innerHTML = '<div class="media-file"><span>📎</span><span>暂无媒体文件，可点「替换媒体」添加</span></div>';
  }
  $("mv-tip").textContent = "已保存到本机；手机端回到 App 会自动接收";
}

async function saveMedia() {
  const id = state.active;
  if (!id) return;
  let base = state.notes.find(n => n.id === id) || { id: id, type: 2 };
  try {
    const cur = await readJson(`${id}.json`);
    if (cur) base = cur;
  } catch (e) { /* 用元数据兜底 */ }
  const caption = $("mv-caption").value;
  const title = $("mv-title").value.trim() || "未命名";
  const snap = JSON.stringify([title, caption]);
  if (snap === loadedMediaSnap) {
    clearDirty("media");
    return;
  }
  const note = {
    id: id,
    type: base.type === 3 ? 3 : 2,
    title: title,
    content: caption,
    caption: caption,
    mediaPath: base.mediaPath || "",
    mediaMime: base.mediaMime || "",
    durationMs: base.durationMs || 0,
    pages: [],
    inkPath: "",
    updatedAt: Date.now(),
    deviceId: "windows-pc",
    version: (base.version || 0) + 1,
    deleted: false,
    group: base.group || "",
    history: base.history || []
  };
  pushHist(note, "edit", note.title);
  try {
    await writeJson(`${id}.json`, note);
    loadedMediaSnap = snap;
    clearDirty("media");
    $("mv-meta").textContent = `已保存 · v${note.version} · ${fmt(note.updatedAt)}`;
    await scanNotes();
  } catch (e) {
    $("mv-meta").textContent = `保存失败：${e.message}`;
  }
}

async function openText(meta) {
  const seq = ++state.openSeq;
  ["empty", "historyview", "inkview", "mediaview", "huaweiview"]
    .forEach(v => $(v).classList.add("hidden"));
  $("editor").classList.remove("hidden");

  let d = meta;
  let err = "";
  try {
    const full = await readJson(`${meta.id}.json`);
    if (full) d = full;
  } catch (e) {
    err = e.message;
  }
  if (seq !== state.openSeq) return;
  state.textPages = Array.isArray(d.pages) && d.pages.length ? d.pages.slice() : [d.content || ""];
  state.textPage = 0;
  $("ed-title").value = d.title || "";
  renderTextPage();
  loadedTextSnap = JSON.stringify([$("ed-title").value.trim() || "未命名", state.textPages]);
  clearDirty("text");
  $("ed-meta").textContent = err
    ? `读取失败：${err}（文件可能刚被移走，稍后会自动刷新）`
    : `更新于 ${fmt(d.updatedAt)} · v${d.version || 1} · 来源 ${d.deviceId || "-"}`;
}

/** 文字笔记分页栏：页码按钮 + 加页 */
function renderTextPages() {
  const bar = $("ed-pages");
  bar.innerHTML = "";
  state.textPages.forEach((p, i) => {
    const b = document.createElement("button");
    b.textContent = String(i + 1);
    if (i === state.textPage) b.className = "cur";
    b.onclick = () => switchTextPage(i);
    bar.appendChild(b);
  });
  const add = document.createElement("button");
  add.textContent = "＋ 加页";
  add.onclick = () => addTextPage();
  bar.appendChild(add);
}

function renderTextPage() {
  renderTextPages();
  $("ed-content").value = state.textPages[state.textPage] || "";
  $("ed-tip").textContent = `第 ${state.textPage + 1}/${state.textPages.length} 页 · 已保存到本机；手机端回到 App 会自动接收`;
}

function switchTextPage(i) {
  // 先把当前输入框内容写回，避免切换丢字
  state.textPages[state.textPage] = $("ed-content").value;
  state.textPage = i;
  renderTextPage();
}

function addTextPage() {
  state.textPages[state.textPage] = $("ed-content").value;
  state.textPages.push("");
  state.textPage = state.textPages.length - 1;
  renderTextPage();
  saveText();
  $("ed-content").focus();
}

/** 兼容旧格式（单页）并补齐 pages 字段 */
function normInkDoc(doc) {
  if (!doc || typeof doc !== "object") doc = {};
  if (Array.isArray(doc.pages) && doc.pages.length) {
    doc.pages = doc.pages.map((p) => ({
      w: p && p.w > 0 ? p.w : 900,
      h: p && p.h > 0 ? p.h : 1200,
      strokes: p && Array.isArray(p.strokes) ? p.strokes : []
    }));
  } else {
    doc.pages = [{
      w: doc.canvasW > 0 ? doc.canvasW : 1080,
      h: doc.canvasH > 0 ? doc.canvasH : 1920,
      strokes: Array.isArray(doc.strokes) ? doc.strokes : []
    }];
  }
  doc.format = "harmonynote-ink";
  doc.version = 2;
  doc.canvasW = doc.pages[0].w;
  doc.canvasH = doc.pages[0].h;
  doc.strokes = doc.pages[0].strokes;
  return doc;
}

function inkPage() {
  const d = state.inkDoc;
  if (!d || !d.pages || !d.pages.length) return null;
  return d.pages[Math.max(0, Math.min(state.inkPage, d.pages.length - 1))];
}

function updateInkHead() {
  const d = state.inkDoc;
  if (!d) return;
  const pg = inkPage();
  const total = d.pages.length;
  $("ink-hint").textContent = `${total} 页 · 本页 ${pg ? pg.strokes.length : 0} 笔`;
  $("ink-page").textContent = `${state.inkPage + 1} / ${total}`;
}

async function openInk(meta) {
  ["empty", "historyview", "editor", "mediaview", "huaweiview"]
    .forEach(v => $(v).classList.add("hidden"));
  $("inkview").classList.remove("hidden");
  $("ink-title").textContent = meta.title || "手写笔记";

  let doc = null;
  try {
    doc = await readJson(`${meta.id}.ink`);
  } catch (e) {
    doc = null;
  }
  state.inkDoc = normInkDoc(doc);
  loadedInkSnap = JSON.stringify(state.inkDoc);
  state.inkPage = 0;
  updateInkHead();
  // 等布局完成后再取 canvas 尺寸，否则 clientWidth 还是 0，缩放会算错
  requestAnimationFrame(() => {
    fitView();
    renderInk();
  });
}

function closeEditors() {
  stopMediaPlayback();
  state.active = null;
  state.inkDoc = null;
  $("editor").classList.add("hidden");
  $("inkview").classList.add("hidden");
  $("mediaview").classList.add("hidden");
  $("huaweiview").classList.add("hidden");
  $("empty").classList.remove("hidden");
  renderList();
}

// ---------------- 文字保存 ----------------

async function saveText() {
  const id = state.active;
  if (!id) return;
  const meta = state.notes.find(n => n.id === id);
  let base = meta || { id: id, type: 0 };
  try {
    const cur = await readJson(`${id}.json`);
    if (cur) base = cur;
  } catch (e) { /* 用元数据兜底 */ }

  // 把界面上正在编辑的那一页同步进数组
  if (state.textPages.length > 0) {
    state.textPages[state.textPage] = $("ed-content").value;
  }
  const title = $("ed-title").value.trim() || "未命名";
  const snap = JSON.stringify([title, state.textPages]);
  if (snap === loadedTextSnap) {
    clearDirty("text");
    return;
  }
  const note = {
    id: id,
    type: 0,
    title: title,
    content: state.textPages[0] || "",
    pages: state.textPages.slice(),
    inkPath: "",
    updatedAt: Date.now(),
    deviceId: "windows-pc",
    version: (base.version || 0) + 1,
    deleted: false,
    group: base.group || "",
    history: base.history || []
  };
  pushHist(note, "edit", note.title);
  try {
    await writeJson(`${id}.json`, note);
    loadedTextSnap = snap;
    clearDirty("text");
    $("ed-meta").textContent = `已保存 · v${note.version} · ${fmt(note.updatedAt)}`;
    await scanNotes();
  } catch (e) {
    $("ed-meta").textContent = `保存失败：${e.message}（Windows 文件服务可能未启动）`;
  }
}

// ---------------- 手写板 ----------------

let drawing = false;
let curStroke = null;
let lastPt = null;

/** 整页等比适配到可视区：按页面自身尺寸缩放，手机/电脑不同画布都能完整显示 */
function fitView() {
  const cv = $("ink-canvas");
  const w = cv.clientWidth || 800;
  const h = cv.clientHeight || 600;
  const pg = inkPage();
  if (!pg) {
    state.view = { s: 1, ox: 0, oy: 0 };
    return;
  }
  const pad = 18;
  let s = Math.min((w - pad * 2) / pg.w, (h - pad * 2) / pg.h);
  s = Math.max(0.05, Math.min(s, 4));
  state.view = {
    s: s,
    ox: (w - pg.w * s) / 2,
    oy: (h - pg.h * s) / 2
  };
}

function renderInk() {
  const cv = $("ink-canvas");
  const ctx = cv.getContext("2d");
  const dpr = window.devicePixelRatio || 1;
  const w = cv.clientWidth || 1;
  const h = cv.clientHeight || 1;

  if (cv.width !== Math.round(w * dpr) || cv.height !== Math.round(h * dpr)) {
    cv.width = Math.round(w * dpr);
    cv.height = Math.round(h * dpr);
  }
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.fillStyle = "#e6eaf2";
  ctx.fillRect(0, 0, w, h);

  const pg = inkPage();
  if (!pg) return;
  const v = state.view;
  ctx.save();
  ctx.translate(v.ox, v.oy);
  ctx.scale(v.s, v.s);

  // 纸张 + 边框
  ctx.fillStyle = "#ffffff";
  ctx.fillRect(0, 0, pg.w, pg.h);
  ctx.strokeStyle = "#d5dbe6";
  ctx.lineWidth = 1 / v.s;
  ctx.strokeRect(0, 0, pg.w, pg.h);

  for (const st of pg.strokes) drawStroke(ctx, st);
  ctx.restore();
}

function drawStroke(ctx, s) {
  const pts = s.points || [];
  if (pts.length === 0) return;
  ctx.strokeStyle = s.color || "#1a1a1a";
  ctx.lineWidth = s.width || 3;
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  ctx.beginPath();
  ctx.moveTo(pts[0][0], pts[0][1]);
  for (let i = 1; i < pts.length; i++) ctx.lineTo(pts[i][0], pts[i][1]);
  if (pts.length === 1) ctx.lineTo(pts[0][0] + 0.5, pts[0][1] + 0.5);
  ctx.stroke();
}

function toDoc(e) {
  const cv = $("ink-canvas");
  const r = cv.getBoundingClientRect();
  const v = state.view;
  return [
    (e.clientX - r.left - v.ox) / v.s,
    (e.clientY - r.top - v.oy) / v.s,
    e.pressure || 1,
    Date.now()
  ];
}

function bindInk() {
  const cv = $("ink-canvas");

  cv.addEventListener("pointerdown", (e) => {
    const pg = inkPage();
    if (!pg) return;
    const p = toDoc(e);
    // 页面外（灰色留白）不落笔
    if (p[0] < 0 || p[1] < 0 || p[0] > pg.w || p[1] > pg.h) return;
    drawing = true;
    cv.setPointerCapture(e.pointerId);
    const w = (e.pointerType === "pen" ? 2.5 : 4) / Math.max(state.view.s, 0.05);
    curStroke = { color: "#1a1a1a", width: w, points: [p] };
    pg.strokes.push(curStroke);
    lastPt = p;
  });

  cv.addEventListener("pointermove", (e) => {
    const pg = inkPage();
    if (!drawing || !curStroke || !pg) return;
    const p = toDoc(e);
    p[0] = Math.max(0, Math.min(p[0], pg.w));
    p[1] = Math.max(0, Math.min(p[1], pg.h));
    curStroke.points.push(p);

    // 只绘制增量线段，避免每次全量重绘
    const ctx = cv.getContext("2d");
    const dpr = window.devicePixelRatio || 1;
    const v = state.view;
    ctx.save();
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.translate(v.ox, v.oy);
    ctx.scale(v.s, v.s);
    ctx.strokeStyle = curStroke.color;
    ctx.lineWidth = curStroke.width;
    ctx.lineCap = "round";
    ctx.lineJoin = "round";
    ctx.beginPath();
    ctx.moveTo(lastPt[0], lastPt[1]);
    ctx.lineTo(p[0], p[1]);
    ctx.stroke();
    ctx.restore();

    lastPt = p;
  });

  const finish = async () => {
    if (!drawing) return;
    drawing = false;
    curStroke = null;
    lastPt = null;
    updateInkHead();
    await persistInk();
  };
  cv.addEventListener("pointerup", finish);
  cv.addEventListener("pointercancel", finish);
}

async function persistInk() {
  const id = state.active;
  if (!id || !state.inkDoc) return;
  const meta = state.notes.find(n => n.id === id);
  const snap = JSON.stringify(state.inkDoc);
  if (snap === loadedInkSnap) return;
  try {
    // 先同步第 1 页镜像字段，旧版本客户端也能看到首页
    state.inkDoc.version = 2;
    state.inkDoc.canvasW = state.inkDoc.pages[0].w;
    state.inkDoc.canvasH = state.inkDoc.pages[0].h;
    state.inkDoc.strokes = state.inkDoc.pages[0].strokes;
    await writeJson(`${id}.ink`, state.inkDoc);
    const note = {
      id: id,
      type: 1,
      title: meta ? (meta.title || "手写笔记") : "手写笔记",
      content: "",
      inkPath: `${id}.ink`,
      updatedAt: Date.now(),
      deviceId: "windows-pc",
      version: ((meta && meta.version) || 0) + 1,
      deleted: false,
      group: (meta && meta.group) || "",
      history: (meta && meta.history) || []
    };
    pushHist(note, "edit", note.title);
    await writeJson(`${id}.json`, note);
    loadedInkSnap = snap;
    await scanNotes();
  } catch (e) {
    $("ink-hint").textContent = "保存失败：" + e.message;
  }
}

/** 切换手写页码：切页后重新适配并重绘 */
function gotoInkPage(i) {
  const d = state.inkDoc;
  if (!d) return;
  state.inkPage = Math.max(0, Math.min(i, d.pages.length - 1));
  updateInkHead();
  fitView();
  renderInk();
}

function addInkPage() {
  const d = state.inkDoc;
  if (!d) return;
  const cur = inkPage();
  d.pages.push({ w: cur.w, h: cur.h, strokes: [] });
  state.inkPage = d.pages.length - 1;
  updateInkHead();
  fitView();
  renderInk();
  persistInk();
}

function setupInkTools() {
  document.querySelectorAll(".ink-tools button").forEach(b => {
    b.onclick = async () => {
      const act = b.dataset.act;
      if (!state.inkDoc) return;
      const pg = inkPage();

      if (act === "prev") {
        gotoInkPage(state.inkPage - 1);
      } else if (act === "next") {
        gotoInkPage(state.inkPage + 1);
      } else if (act === "add") {
        addInkPage();
      } else if (act === "undo") {
        if (!pg) return;
        pg.strokes.pop();
        renderInk();
        updateInkHead();
        await persistInk();
      } else if (act === "erase-all") {
        openModal("清空本页", `将删除第 ${state.inkPage + 1} 页的全部笔迹，不可撤销。`, null, async () => {
          if (!pg) return;
          pg.strokes = [];
          renderInk();
          updateInkHead();
          await persistInk();
        }, true);
      } else if (act === "save") {
        await persistInk();
        if (!$("ink-hint").textContent.startsWith("保存失败")) {
          $("ink-hint").textContent = `已保存 · ${fmt(Date.now())}`;
        }
      } else if (act === "fit") {
        fitView();
        renderInk();
      }
    };
  });
}

// ---------------- 图片 / 语音媒体 ----------------

function pickMedia(kind, mode, id) {
  state.mediaPick = { kind: kind, mode: mode, id: id || null };
  const inp = $(kind === "image" ? "file-image" : "file-audio");
  inp.value = "";
  inp.click();
}

async function handleMediaPicked(file) {
  const pick = state.mediaPick;
  state.mediaPick = null;
  if (!file || !pick) return;
  await createMediaNote(pick.kind, file, pick.mode, pick.id, 0);
}

async function createMediaNote(kind, file, mode, replaceId, durationMs) {
  try {
    if (!file) return;
    if (file.size > MAX_MEDIA_BYTES) throw new Error("媒体文件超过 32MB，请先压缩再试");
    const bytes = await readFileBytes(file);
    const ext = fileExt(file, kind);
    const mime = file.type || (kind === "image" ? "image/jpeg" : "audio/webm");
    const id = mode === "replace" ? replaceId : uuid();
    let base = null;
    if (mode === "replace") {
      base = await readJson(`${id}.json`);
    }
    const mp = `${id}.${ext}`;
    await writeBin(mp, bytes);
    const titleFromFile = (file.name || "").replace(/\.[^.]+$/, "") || (kind === "image" ? "图片笔记" : "语音笔记");
    const caption = base ? (base.caption || base.content || "") : "";
    const note = {
      id: id,
      type: kind === "image" ? 2 : 3,
      title: base ? (base.title || titleFromFile) : titleFromFile,
      content: caption,
      caption: caption,
      mediaPath: mp,
      mediaMime: mime,
      durationMs: durationMs || ((base && base.durationMs) || 0),
      pages: [],
      inkPath: "",
      updatedAt: Date.now(),
      deviceId: "windows-pc",
      version: mode === "replace" ? ((base && base.version) || 0) + 1 : 1,
      deleted: false,
      group: base ? (base.group || "") : "",
      history: base ? (base.history || []) : []
    };
    if (mode === "new") pushHist(note, "create", `新建「${note.title}」`);
    else pushHist(note, "edit", "替换媒体");
    await writeJson(`${id}.json`, note);
    if (base && base.mediaPath && base.mediaPath !== mp) await deleteRemote(base.mediaPath);
    await scanNotes();
    await openNote(id);
  } catch (e) {
    alert("媒体保存失败：" + (e && e.message ? e.message : e));
  }
}

async function startRecord() {
  if (state.rec.active) return;
  if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia || !window.MediaRecorder) {
    openModal("无法录音", "当前环境不支持麦克风录音，可导入已有音频文件作为语音笔记。", null,
      () => pickMedia("audio", "new"), false);
    return;
  }
  try {
    const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    const cands = ["audio/webm;codecs=opus", "audio/webm", "audio/mp4", "audio/ogg;codecs=opus"];
    const mime = cands.find(m => MediaRecorder.isTypeSupported(m)) || "";
    const rec = new MediaRecorder(stream, mime ? { mimeType: mime } : undefined);
    const r = { active: true, rec: rec, chunks: [], timer: 0, start: Date.now(), stream: stream };
    state.rec = r;
    rec.ondataavailable = (e) => { if (e.data && e.data.size) r.chunks.push(e.data); };
    rec.start(500);
    const tick = () => {
      const s = Math.floor((Date.now() - r.start) / 1000);
      $("rec-time").textContent = `${String(Math.floor(s / 60)).padStart(2, "0")}:${String(s % 60).padStart(2, "0")}`;
    };
    tick();
    r.timer = setInterval(tick, 250);
    $("rec-bar").classList.remove("hidden");
  } catch (e) {
    openModal("麦克风不可用",
      "无法访问麦克风（" + (e && e.message ? e.message : e) + "）。可导入已有音频文件作为语音笔记。",
      null, () => pickMedia("audio", "new"), false);
  }
}

function stopRecord(save) {
  const r = state.rec;
  if (!r || !r.active) return;
  r.active = false;
  clearInterval(r.timer);
  $("rec-bar").classList.add("hidden");
  const durationMs = Date.now() - r.start;
  r.rec.onstop = async () => {
    r.stream.getTracks().forEach(t => t.stop());
    if (!save || !r.chunks.length) return;
    const mime = r.rec.mimeType || "audio/webm";
    const ext = mime.includes("mp4") ? "m4a" : mime.includes("ogg") ? "ogg" : "webm";
    const blob = new Blob(r.chunks, { type: mime });
    const file = new File([blob], `recording.${ext}`, { type: mime });
    await createMediaNote("audio", file, "new", null, durationMs);
  };
  try {
    if (r.rec.state !== "inactive") r.rec.stop();
    else r.stream.getTracks().forEach(t => t.stop());
  } catch (e) {
    r.stream.getTracks().forEach(t => t.stop());
  }
}

// ---------------- 管理菜单 ----------------

function showMenu(id, anchor, pos) {
  const n = state.notes.find(x => x.id === id);
  if (!n) return;
  state.menuId = id;

  const items = n.deleted
    ? [["restore", "↩ 恢复"], ["rename", "✎ 重命名"], ["purge", "🗑 彻底删除", "danger"]]
    : [["move", "📁 移动到分组"], ["copy", "⧉ 复制到分组"], ["rename", "✎ 重命名"],
       ["trash", "🗑 移入回收站", "danger"]];

  const m = $("menu");
  m.innerHTML = "";
  for (const [act, label, cls] of items) {
    const b = document.createElement("button");
    b.textContent = label;
    if (cls) b.className = cls;
    b.onclick = (ev) => {
      ev.stopPropagation();
      if (act === "move" || act === "copy") {
        // 二级菜单选目标组，避免直接弹出输入框打断操作；以当前菜单为锚点定位
        showGroupMenu(id, act, m);
      } else {
        hideMenu();
        doAction(act, id);
      }
    };
    m.appendChild(b);
  }

  m.classList.remove("hidden");
  const mw = m.offsetWidth || 150;
  const mh = m.offsetHeight || 90;
  if (pos) {
    m.style.left = Math.max(8, Math.min(pos.x, window.innerWidth - mw - 8)) + "px";
    m.style.top = Math.max(8, Math.min(pos.y, window.innerHeight - mh - 8)) + "px";
  } else {
    const r = anchor.getBoundingClientRect();
    m.style.left = Math.max(8, Math.min(r.left - mw + 28, window.innerWidth - mw - 8)) + "px";
    m.style.top = Math.max(8, Math.min(r.bottom + 4, window.innerHeight - mh - 8)) + "px";
  }
}

/** 组选择二级菜单：列出现有组 + 新建组输入 */
function showGroupMenu(id, mode, anchor) {
  const m = $("menu");
  m.innerHTML = "";
  const mk = (label, fn, cls) => {
    const b = document.createElement("button");
    b.textContent = label;
    if (cls) b.className = cls;
    b.onclick = (ev) => { ev.stopPropagation(); hideMenu(); fn(); };
    m.appendChild(b);
  };
  mk(mode === "copy" ? "⧉ 复制到「未分组」" : "📁 移到「未分组」",
    () => doAction(mode, id, ""));
  for (const g of state.groups) {
    mk(mode === "copy" ? `⧉ 复制到「${g}」` : `📁 移到「${g}」`, () => doAction(mode, id, g));
  }
  mk("＋ 新组名…", () => {
    openModal(mode === "copy" ? "复制到新分组" : "移动到新分组", "输入分组名称", "",
      async (val) => {
        const g = (val || "").trim();
        if (!g) throw new Error("分组名不能为空");
        await doAction(mode, id, g);
      });
  });

  m.classList.remove("hidden");
  const r = anchor.getBoundingClientRect();
  const mw = m.offsetWidth || 170;
  const mh = m.offsetHeight || 90;
  m.style.left = Math.max(8, Math.min(r.left - mw + 28, window.innerWidth - mw - 8)) + "px";
  m.style.top = Math.max(8, Math.min(r.bottom + 4, window.innerHeight - mh - 8)) + "px";
}

function hideMenu() {
  $("menu").classList.add("hidden");
  state.menuId = null;
}

/** 读-改-写一条笔记；带 act/detail 时同步写操作记录 */
async function patchNote(id, fn, act, detail) {
  let note = null;
  try {
    note = await readJson(`${id}.json`);
  } catch (e) {
    note = state.notes.find(x => x.id === id) || null;
  }
  if (!note) return;
  fn(note);
  note.updatedAt = Date.now();
  note.deviceId = "windows-pc";
  note.version = (note.version || 1) + 1;
  if (act) pushHist(note, act, detail || note.title || "未命名");
  await writeJson(`${id}.json`, note);
}

async function doAction(act, id, group) {
  const n = state.notes.find(x => x.id === id);
  if (!n) return;
  const title = n.title || "未命名";

  if (act === "rename") {
    openModal("重命名", "输入新的标题", title, async (val) => {
      const t = (val || "").trim();
      if (!t) throw new Error("标题不能为空");
      await patchNote(id, (note) => { note.title = t; }, "edit", `重命名为「${t}」`);
      if (state.active === id) {
        if (n.type === 0) $("ed-title").value = t;
        else if (n.type === 2 || n.type === 3) $("mv-title").value = t;
        else $("ink-title").textContent = t;
      }
    });
    return;
  }

  if (act === "move") {
    const from = n.group || "未分组";
    await patchNote(id, (note) => { note.group = group || ""; }, "move",
      group ? `从「${from}」移动到「${group}」` : `从「${from}」移出分组`);
    if (group) {
      const gs = await readGroupsFile();
      if (gs.indexOf(group) < 0) {
        gs.push(group);
        await writeGroupsFile(gs);
      }
    }
    await loadGroups();
    return;
  }

  if (act === "copy") {
    const nid = uuid();
    let src = null;
    try { src = await readJson(`${id}.json`); } catch (e) { src = null; }
    if (!src) src = n;
    const cp = Object.assign({}, src);
    cp.id = nid;
    cp.title = `${src.title} 副本`;
    cp.group = group || "";
    cp.updatedAt = Date.now();
    cp.deviceId = "windows-pc";
    cp.version = 1;
    cp.deleted = false;
    cp.history = [];
    await writeJson(`${nid}.json`, cp);
    pushHist(cp, "copy", group ? `复制自「${title}」到「${group}」` : `复制自「${title}」`);
    await writeJson(`${nid}.json`, cp);
    if (src.type === 1) {
      try {
        const ink = await readJson(`${id}.ink`);
        await writeJson(`${nid}.ink`, ink);
      } catch (e) { /* 没有笔迹文件就算了 */ }
    }
    if ((src.type === 2 || src.type === 3) && src.mediaPath) {
      try {
        const bytes = await readBin(src.mediaPath);
        const ext = src.mediaPath.split(".").pop().toLowerCase();
        cp.mediaPath = `${nid}.${ext}`;
        await writeBin(cp.mediaPath, bytes);
        await writeJson(`${nid}.json`, cp);
      } catch (e) { /* 媒体文件缺失时保留空媒体笔记 */ }
    }
    if (group) {
      const gs = await readGroupsFile();
      if (gs.indexOf(group) < 0) {
        gs.push(group);
        await writeGroupsFile(gs);
      }
    }
    await loadGroups();
    return;
  }

  if (act === "trash") {
    const cloud = noteIsCloud(n);
    const tip = cloud
      ? "\n\n此条来自华为云，本机删除不会回写云端；如需删除云端原件，请先点「去华为云核对」在官网操作。"
      : "";
    openModal("移入回收站", `「${title}」将进入回收站，可随时恢复。${tip}`, null, async () => {
      await patchNote(id, (note) => { note.deleted = true; }, "trash", "移入回收站");
      if (state.active === id) closeEditors();
    }, true, cloud);
    return;
  }

  if (act === "restore") {
    openModal("恢复笔记", `「${title}」将回到笔记列表。`, null, async () => {
      await patchNote(id, (note) => { note.deleted = false; }, "restore", "从回收站恢复");
      switchView("notes");
    });
    return;
  }

  if (act === "purge") {
    const cloud = noteIsCloud(n);
    const tip = cloud
      ? "\n\n此条来自华为云，彻底删除只作用于本机与手机副本，不会改动云端；如需删除云端原件，请先点「去华为云核对」在官网操作。"
      : "";
    openModal("彻底删除", `删除后无法恢复，手机端下次同步也会删掉这份副本。确定吗？${tip}`, null, async () => {
      await appendGlobalLog({ t: Date.now(), act: "purge", detail: `彻底删除「${title}」`, dev: "windows-pc" });
      await deleteRemote(`${id}.json`);
      if (n.type === 1) await deleteRemote(`${id}.ink`);
      if (state.active === id) closeEditors();
    }, true, cloud);
  }
}

// ---------------- 模态框 ----------------

function openModal(title, msg, inputVal, ok, danger, verify) {
  $("mo-title").textContent = title;
  $("mo-msg").textContent = msg;
  $("mo-verify").classList.toggle("hidden", !verify);

  const inp = $("mo-input");
  state.modalHasInput = inputVal !== null;
  if (state.modalHasInput) {
    inp.classList.remove("hidden");
    inp.value = inputVal;
  } else {
    inp.classList.add("hidden");
    inp.value = "";
  }
  $("mo-ok").className = danger ? "danger" : "primary";
  state.modalOk = ok;

  $("modal").classList.remove("hidden");
  if (state.modalHasInput) {
    setTimeout(() => { inp.focus(); inp.select(); }, 40);
  }
}

function closeModal() {
  $("modal").classList.add("hidden");
  $("mo-verify").classList.add("hidden");
  state.modalOk = null;
  state.modalHasInput = false;
}

// ---------------- UI 绑定 ----------------

async function switchView(tab) {
  await flushPendingSave();
  state.tab = tab;
  if (tab !== "notes") {
    state.batch = false;
    state.sel = [];
  }
  $("tab-notes").classList.toggle("active", tab === "notes");
  $("tab-groups").classList.toggle("active", tab === "groups");
  $("tab-history").classList.toggle("active", tab === "history");
  $("tab-trash").classList.toggle("active", tab === "trash");
  $("tab-about").classList.toggle("active", tab === "about");
  $("btn-purge-all").classList.toggle("hidden", tab !== "trash");
  $("batch-bar").classList.toggle("hidden", tab !== "notes");
  $("aboutview").classList.toggle("hidden", tab !== "about");
  $("cloud-tip").classList.toggle("hidden",
    state.sourceFilter !== "huawei-cloud" || tab === "huawei" || tab === "about");
  $("btn-batch-del").classList.add("hidden");
  if (tab !== "history") {
    closeEditors();
    $("empty").classList.toggle("hidden", false);
  }
  if (tab === "huawei") {
    $("huaweiview").classList.remove("hidden");
    $("empty").classList.add("hidden");
    openHuaweiView();
  } else {
    $("huaweiview").classList.add("hidden");
  }
  renderList();
}

async function openHuaweiView() {
  try {
    const has = await window.__TAURI__.core.invoke("has_credential");
    $("hw-status").textContent = has
      ? "已在本机保存加密登录会话，可直接下行同步。"
      : "尚未登录。请点击「打开 cloud.huawei.com 官方登录」，在官方页面完成登录。";
  } catch (e) {
    $("hw-status").textContent = "登录状态读取失败：" + (e && e.message ? e.message : e);
  }
}

async function batchDelete() {
  const ids = state.sel.slice(0);
  if (ids.length === 0) return;
  const hasCloud = ids.some(id => {
    const n = state.notes.find(x => x.id === id);
    return n && noteIsCloud(n);
  });
  const tip = hasCloud
    ? "\n\n其中包含来自华为云的笔记，本机删除不会回写云端；如需删除云端原件，请先点「去华为云核对」在官网操作。"
    : "";
  openModal("批量删除", `选中的 ${ids.length} 条笔记将移入回收站（可在回收站恢复），并同步到手机。${tip}`, null, async () => {
    for (const id of ids) {
      await patchNote(id, (note) => { note.deleted = true; }, "trash", "移入回收站");
    }
    state.sel = [];
    state.batch = false;
    $("btn-batch").textContent = "☑ 多选";
  }, true, hasCloud);
}

function bindUI() {
  // 列表事件委托：列表被定时扫描或同步重绘时不会丢失点击
  const listEl = $("note-list");
  listEl.addEventListener("click", (ev) => {
    const li = ev.target.closest("li[data-id]");
    if (!li) return;
    const n = state.notes.find(x => x.id === li.dataset.id);
    if (!n) return;
    const more = ev.target.closest(".more");
    if (more) {
      // 阻止冒泡到 document 的「点击空白处关闭菜单」，否则菜单刚弹出即被关掉
      ev.stopPropagation();
      showMenu(n.id, more);
      return;
    }
    if (ev.target.closest(".pick")) return;
    if (state.batch && !n.deleted) {
      toggleSel(n.id);
      renderList();
      return;
    }
    openNote(n.id);
  });
  listEl.addEventListener("change", (ev) => {
    if (!ev.target.classList.contains("pick")) return;
    const li = ev.target.closest("li[data-id]");
    if (li) toggleSel(li.dataset.id);
  });
  // 右键笔记行：弹出云记事自己的管理菜单，而不是 WebView2(Edge) 默认菜单
  listEl.addEventListener("contextmenu", (ev) => {
    const li = ev.target.closest("li[data-id]");
    if (!li) return;
    ev.preventDefault();
    ev.stopPropagation();
    const n = state.notes.find(x => x.id === li.dataset.id);
    if (n) {
      showMenu(n.id, li, { x: ev.clientX, y: ev.clientY });
    }
  });

  // 来源分区：本机 / 华为云
  function applySourceFilter(src) {
    state.sourceFilter = src;
    document.querySelectorAll(".src-tab").forEach(b => {
      b.classList.toggle("active", b.dataset.src === src);
    });
    $("cloud-tip").classList.toggle("hidden",
      src !== "huawei-cloud" || state.tab === "huawei" || state.tab === "about");
    renderList();
  }
  document.querySelectorAll(".src-tab").forEach(b => {
    b.onclick = async () => {
      if (state.tab === "huawei" || state.tab === "about") await switchView("notes");
      applySourceFilter(b.dataset.src);
    };
  });
  $("cloud-tip-link").onclick = openHwCloudVerify;
  $("hw-verify").onclick = openHwCloudVerify;
  $("mo-verify").onclick = openHwCloudVerify;

  $("tab-notes").onclick = () => switchView("notes");
  $("tab-groups").onclick = () => switchView("groups");
  $("tab-history").onclick = () => switchView("history");
  $("tab-trash").onclick = () => switchView("trash");
  $("tab-about").onclick = () => switchView("about");

  $("btn-batch").onclick = () => {
    state.batch = !state.batch;
    state.sel = [];
    $("btn-batch").textContent = state.batch ? "退出多选" : "☑ 多选";
    $("btn-batch-del").classList.add("hidden");
    renderList();
  };
  $("btn-batch-del").onclick = batchDelete;

  $("btn-new-text").onclick = async () => {
    const id = uuid();
    try {
      await writeJson(`${id}.json`, {
        id: id, type: 0, title: "新建笔记", content: "", inkPath: "",
        updatedAt: Date.now(), deviceId: "windows-pc", version: 1, deleted: false,
        group: "", history: [{ t: Date.now(), act: "create", detail: "新建「新建笔记」", dev: "windows-pc" }]
      });
      await scanNotes();
      await openNote(id);
      $("ed-title").focus();
      $("ed-title").select();
    } catch (e) {
      alert("新建失败：" + e.message);
    }
  };

  $("btn-new-ink").onclick = async () => {
    const id = uuid();
    try {
      const page = { w: 900, h: 1200, strokes: [] };
      await writeJson(`${id}.ink`, {
        format: "harmonynote-ink", version: 2,
        canvasW: page.w, canvasH: page.h, strokes: [],
        pages: [page]
      });
      await writeJson(`${id}.json`, {
        id: id, type: 1, title: "手写笔记", content: "", inkPath: `${id}.ink`,
        updatedAt: Date.now(), deviceId: "windows-pc", version: 1, deleted: false,
        group: "", history: [{ t: Date.now(), act: "create", detail: "新建「手写笔记」", dev: "windows-pc" }]
      });
      await scanNotes();
      await openNote(id);
    } catch (e) {
      alert("新建失败：" + e.message);
    }
  };

  $("btn-new-image").onclick = () => pickMedia("image", "new");
  $("btn-new-audio").onclick = () => startRecord();
  $("file-image").onchange = (e) => handleMediaPicked(e.target.files && e.target.files[0]);
  $("file-audio").onchange = (e) => handleMediaPicked(e.target.files && e.target.files[0]);
  $("mv-save").onclick = saveMedia;
  $("mv-replace").onclick = () => {
    const n = state.notes.find(x => x.id === state.active);
    if (!n) return;
    pickMedia(n.type === 3 ? "audio" : "image", "replace", n.id);
  };
  $("rec-stop").onclick = () => stopRecord(true);
  $("rec-cancel").onclick = () => stopRecord(false);

  // 把图片文件直接拖进主区也能快速新建图片笔记
  const main = $("main");
  main.addEventListener("dragover", (e) => {
    if (e.dataTransfer && Array.from(e.dataTransfer.types || []).includes("Files")) {
      e.preventDefault();
    }
  });
  main.addEventListener("drop", (e) => {
    if (!e.dataTransfer || !e.dataTransfer.files || !e.dataTransfer.files.length) return;
    const f = e.dataTransfer.files[0];
    if ((f.type || "").startsWith("image/")) {
      e.preventDefault();
      createMediaNote("image", f, "new");
    } else if ((f.type || "").startsWith("audio/")) {
      e.preventDefault();
      createMediaNote("audio", f, "new");
    }
  });

  $("btn-purge-all").onclick = () => {
    openModal("清空回收站", "回收站里的全部笔记将被彻底删除，且同步到手机端。此操作不可恢复。", null, async () => {
      try {
        await window.__TAURI__.core.invoke("purge_trash");
      } catch (e) {
        alert("清空失败：" + e.message);
      }
      closeEditors();
    }, true);
  };

  $("btn-huawei").onclick = () => switchView("huawei");
  $("hw-open-login").onclick = async () => {
    try {
      await window.__TAURI__.core.invoke("open_huawei_login", {
        remember: $("hw-remember").checked
      });
      $("hw-status").textContent = "已拉起 Edge 独立窗口打开 cloud.huawei.com 官方页面；请在该窗口完成华为账号登录，成功后保持窗口打开并手动点击「立即同步华为云备忘录」，同步完成后再关闭窗口。";
    } catch (e) {
      $("hw-status").textContent = "打开浏览器失败：" + (e && e.message ? e.message : e);
    }
  };
  $("hw-clear").onclick = async () => {
    try {
      await window.__TAURI__.core.invoke("clear_credential");
      $("hw-status").textContent = "本机登录会话已清除。";
    } catch (e) {
      $("hw-status").textContent = "清除失败：" + (e && e.message ? e.message : e);
    }
  };
  if (window.__TAURI__ && window.__TAURI__.event) {
    window.__TAURI__.event.listen("huawei-login-done", (e) => {
      $("hw-status").textContent = (e && e.payload) || "登录状态已更新";
    });
    window.__TAURI__.event.listen("huawei-sync-progress", (e) => {
      const text = (e && e.payload) || "正在同步…";
      $("hw-status").textContent = text;
      $("hw-sync").textContent = "⏳ " + text;
    });
  }
  $("hw-sync").onclick = async () => {
    const btn = $("hw-sync");
    btn.disabled = true;
    btn.textContent = "⏳ 正在连接华为云空间…";
    $("hw-status").textContent = "正在从华为云空间拉取变化项（仅本机写入）…";
    try {
      const msg = await window.__TAURI__.core.invoke("sync_huawei_notes");
      $("hw-status").textContent = msg;
      await scanNotes();
    } catch (e) {
      $("hw-status").textContent = "同步失败：" + (e && e.message ? e.message : e);
    } finally {
      btn.disabled = false;
      btn.textContent = "⬇ 立即同步华为云备忘录";
    }
  };

  $("btn-open-dir").onclick = async () => {
    try {
      const dir = await window.__TAURI__.core.invoke("notes_dir");
      await window.__TAURI__.core.invoke("open_notes_dir", { dir: dir });
    } catch (e) {
      alert("打开目录失败：" + e.message);
    }
  };

  $("btn-firewall").onclick = async () => {
    try {
      const done = await requestFirewall();
      if (done) {
        openModal("已放行", "防火墙规则已添加，手机现在可以连上这台电脑了。", null, null, false);
      } else {
        openModal("尚未放行",
          "若刚才点了「否」，可以再试一次；若当前账号没有管理员权限，" +
          "请右键以管理员身份运行本程序后再点「防火墙放行」。",
          null, null, false);
      }
    } catch (e) {
      openModal("无法执行", "当前环境不支持自动放行，请手动在 Windows 防火墙中允许本程序。", null, null, false);
    }
  };

  $("ed-save").onclick = saveText;
  $("ed-title").addEventListener("input", () => markDirty("text"));
  $("ed-content").addEventListener("input", () => markDirty("text"));
  $("mv-title").addEventListener("input", () => markDirty("media"));
  $("mv-caption").addEventListener("input", () => markDirty("media"));

  $("mo-ok").onclick = async () => {
    const fn = state.modalOk;
    const val = state.modalHasInput ? $("mo-input").value : null;
    closeModal();
    if (fn) {
      try {
        await fn(val);
      } catch (e) {
        alert("操作失败：" + (e && e.message ? e.message : e));
      }
    }
    await scanNotes();
  };
  $("mo-cancel").onclick = closeModal;
  $("modal").onclick = (e) => { if (e.target === $("modal")) closeModal(); };

  $("mo-input").addEventListener("keydown", (e) => {
    if (e.key === "Enter") $("mo-ok").click();
    if (e.key === "Escape") closeModal();
  });

  document.addEventListener("click", (e) => {
    if (e.target.closest && e.target.closest(".more")) return;
    if (!$("menu").classList.contains("hidden") && !$("menu").contains(e.target)) hideMenu();
  });
  // 非输入区域一律屏蔽 WebView2 原生右键菜单（另存为/打印等）
  document.addEventListener("contextmenu", (e) => {
    if (e.target.closest && e.target.closest("input, textarea, [contenteditable='true']")) return;
    e.preventDefault();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") { hideMenu(); closeModal(); }
  });

  window.addEventListener("resize", () => {
    if (!state.inkDoc || $("inkview").classList.contains("hidden")) return;
    fitView();
    renderInk();
  });

  setupInkTools();
  bindInk();
}

// ---------------- 初始化 ----------------

let serverAddr = "127.0.0.1:8787";

function fmtAgo(ts) {
  if (!ts) return "";
  const s = Math.max(0, Math.floor((Date.now() - ts) / 1000));
  if (s < 60) return "刚刚";
  if (s < 3600) return `${Math.floor(s / 60)} 分钟前`;
  if (s < 86400) return `${Math.floor(s / 3600)} 小时前`;
  return `${Math.floor(s / 86400)} 天前`;
}

// 电脑端是被动接收方：这里显示本机地址，以及手机上次连入的时间。
// 手机每次同步都会先请求 /api/notes，后端会把时间戳写到 _last_pull。
async function refreshServerInfo() {
  try {
    const info = await window.__TAURI__.core.invoke("server_info");
    if (info && info.bound === false) {
      $("srv-info").textContent = `端口 ${info.port} 被占用`;
      return;
    }
    serverAddr = `${info.ip || "127.0.0.1"}:${info.port || 8787}`;
    $("srv-info").textContent = serverAddr;
    const line = $("sync-line");
    if (line) {
      line.textContent = info.lastPull
        ? `手机上次同步：${fmtAgo(info.lastPull)}`
        : "手机尚未连接过 · 在手机端点「同步」";
    }
  } catch (e) {
    $("srv-info").textContent = "127.0.0.1:8787";
  }
}

// ---------------- 防火墙放行 ----------------

/** 触发 UAC 添加放行规则；返回是否真的添加成功 */
async function requestFirewall() {
  return await window.__TAURI__.core.invoke("open_firewall");
}

/** 启动时静默检查：没有规则才提示，避免每次打开都弹窗 */
async function ensureFirewall() {
  try {
    const ok = await window.__TAURI__.core.invoke("firewall_status");
    if (ok) return;
    openModal("允许手机连接本机",
      "手机同步笔记需要允许本程序通过 Windows 防火墙（TCP 8787）。" +
      "点击「确定」后，请在系统弹窗中选择「是」。选择「否」手机将无法连接这台电脑，" +
      "可稍后用左下角「防火墙放行」重试。",
      null,
      async () => {
        const done = await requestFirewall();
        if (!done) {
          openModal("尚未放行",
            "系统没有完成放行：可能点了「否」，或当前账号没有管理员权限。" +
            "可右键以管理员身份运行后，再点「防火墙放行」重试。",
            null, null, false);
        }
      });
  } catch (e) {
    // 非 Windows 或旧版本没有该命令，忽略
  }
}

async function copyAddr() {
  const btn = $("btn-copy-addr");
  let ok = false;
  try {
    await navigator.clipboard.writeText(serverAddr);
    ok = true;
  } catch (e) { /* 回退到 execCommand */ }
  if (!ok) {
    const ta = document.createElement("textarea");
    ta.value = serverAddr;
    document.body.appendChild(ta);
    ta.select();
    try { ok = document.execCommand("copy"); } catch (e2) { /* 忽略 */ }
    ta.remove();
  }
  btn.textContent = ok ? "已复制" : "复制失败";
  setTimeout(() => { btn.textContent = "复制地址"; }, 1500);
}

(async function init() {
  try {
    if (!window.__TAURI__) {
      $("srv-info").textContent = "Tauri API 未启用";
      return;
    }
    state.dir = await window.__TAURI__.core.invoke("notes_dir");
    $("dir-info").textContent = state.dir;

    await refreshServerInfo();
    setInterval(refreshServerInfo, 5000);
    $("btn-copy-addr").addEventListener("click", copyAddr);

    bindUI();
    // 安装包已通过 NSIS 钩子放行；万一被拦截/绿色版运行，这里会弹一次提示。
    ensureFirewall();
    await scanNotes();
    setInterval(scanNotes, 3000);
  } catch (e) {
    $("srv-info").textContent = "初始化失败：" + (e && e.message ? e.message : e);
  }
})();
