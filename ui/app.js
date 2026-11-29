(function () {
  "use strict";

  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;
  const { open: openDialog, ask: confirmDialog } = window.__TAURI__.dialog;

  const SYNC_MODES = [
    {
      value: "sync_mirror",
      label: "镜像同步（省空间）",
      desc: "云端与本地保持一致，修改覆盖、删除同步移除",
    },
    {
      value: "copy",
      label: "仅增改不删",
      desc: "只上传新增和更新文件，云端保留已删除文件",
    },
    {
      value: "sync_archive",
      label: "镜像 + 历史归档",
      desc: "同步最新文件，被覆盖或删除的旧版移入云端 history 目录",
    },
  ];

  const MODE_LABEL = {
    sync_mirror: "镜像同步",
    copy: "仅增改不删",
    sync_archive: "镜像 + 历史归档",
  };

  const QUICK_FIELDS = {
    webdav: [
      { key: "url", label: "WebDAV 地址", placeholder: "https://example.com/dav/", required: true },
      {
        key: "vendor",
        label: "服务类型",
        type: "select",
        options: [
          ["other", "通用 WebDAV（标准兼容模式）"],
          ["nextcloud", "Nextcloud"],
          ["owncloud", "ownCloud"],
          ["sharepoint", "SharePoint"],
          ["sharepoint-ntlm", "SharePoint (NTLM 内网)"],
          ["rclone", "rclone WebDAV 服务"],
        ],
        help: "供 rclone 适配不同服务端特性；常规网盘与自建 WebDAV 保持默认「通用 WebDAV」即可",
      },
      { key: "user", label: "用户名 / 邮箱", placeholder: "账号名称" },
      { key: "pass", label: "密码 / 应用授权码", password: true, placeholder: "建议使用应用专用密码" },
    ],
    s3: [
      { key: "provider", label: "S3 服务商", placeholder: "AWS / Cloudflare / Minio / Alibaba / Other", defaultVal: "Other" },
      { key: "endpoint", label: "Endpoint 接入点", placeholder: "https://s3.example.com" },
      { key: "region", label: "Region 区域", placeholder: "如 auto / us-east-1" },
      { key: "access_key_id", label: "Access Key ID", required: true },
      { key: "secret_access_key", label: "Secret Access Key", password: true, required: true },
    ],
    sftp: [
      { key: "host", label: "服务器地址 (Host)", placeholder: "192.168.1.10 或域名", required: true },
      { key: "port", label: "端口", placeholder: "22" },
      { key: "user", label: "SSH 用户名", required: true },
      { key: "pass", label: "密码（若使用密钥可留空）", password: true },
      { key: "key_file", label: "私钥文件路径（可选）", browseFile: true },
    ],
  };

  const state = {
    config: null,
    history: [],
    dataDir: "",
    isReady: false,
    isSyncing: false,
    autostart: false,
    rcloneInfo: null,
    watcherState: { status: "disabled", remaining_secs: 0, total_secs: 20, last_file: null, error: null },
    progress: null,
    providers: [],
    providersLoading: false,
    expandedHistoryIds: new Set(),
    targetTestCache: {},
    saveTimer: null,
    saveSeq: 0,
    configRev: 0,
    initialLowMemory: false,
    activeView: "dashboard",
    targetReturnView: "dashboard",
    folderEditor: null,
    // 存储目标编辑草稿
    editor: {
      isNew: true,
      draft: null,
      modeTab: "webdav",
      providerQuery: "",
      showAdvanced: false,
      revealedKeys: new Set(),
      authorizing: false,
      authCanceled: false,
      authSeq: 0,
      testSeq: 0,
    },
    // 还原清单
    restore: {
      targetId: "",
      remoteSubdir: "",
      files: [],
      loading: false,
      query: "",
      seq: 0,
    },
  };

  const $ = (id) => document.getElementById(id);

  function esc(str) {
    return String(str ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function formatBytes(bytes) {
    const n = Number(bytes) || 0;
    if (n <= 0) return "0 B";
    const units = ["B", "KB", "MB", "GB", "TB"];
    let v = n;
    let i = 0;
    while (v >= 1024 && i + 1 < units.length) {
      v /= 1024;
      i++;
    }
    return `${i === 0 || v >= 100 ? v.toFixed(0) : v.toFixed(2)} ${units[i]}`;
  }

  function formatDuration(ms) {
    const n = Number(ms) || 0;
    if (n < 1000) return `${n} 毫秒`;
    const s = n / 1000;
    if (s < 60) return `${s.toFixed(1)} 秒`;
    const m = Math.floor(s / 60);
    const rem = Math.round(s % 60);
    return `${m} 分 ${rem} 秒`;
  }

  function formatDestination(tgt) {
    const dir = (tgt.remote_dir || "RcloneFlash").trim() || "RcloneFlash";
    const opts = tgt.options || {};
    if (tgt.protocol === "webdav") {
      const url = (opts.url || "").trim();
      const host = url.includes("://") ? url.split("://")[1].split("/")[0] : url;
      return host ? `${host} · /${dir}` : `webdav · /${dir}`;
    }
    if (tgt.protocol === "sftp" || tgt.protocol === "ftp") {
      return opts.host ? `${opts.host} · /${dir}` : `${tgt.protocol} · /${dir}`;
    }
    if (tgt.protocol === "local") return dir;
    return `${tgt.protocol} · ${dir}`;
  }

  function applyTheme(themePref) {
    const sysDark = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches;
    const effective = themePref === "dark" ? "dark" : themePref === "light" ? "light" : sysDark ? "dark" : "light";
    document.documentElement.setAttribute("data-theme", effective);
    const btn = $("btn-theme");
    const labelMap = { system: "主题：跟随系统", light: "主题：浅色", dark: "主题：深色" };
    if (btn) btn.textContent = labelMap[themePref] || "主题：跟随系统";
    const sel = $("set-theme");
    if (sel && sel.value !== themePref) sel.value = themePref;
  }

  function showToast(msg) {
    if (!msg) return;
    $("toast-text").textContent = msg;
    $("toast-banner").classList.remove("hidden");
  }

  function hideToast() {
    $("toast-banner").classList.add("hidden");
  }

  // 同步事件只更新状态和进度，不重建正在编辑的表单。
  function renderStatusAndProgress() {
    const cfg = state.config;
    if (!cfg) return;

    const badge = $("status-badge");
    const ws = state.watcherState || {};
    const skipBtn = $("btn-skip-debounce");
    const syncBtn = $("btn-sync-primary");

    if (state.isSyncing) {
      badge.className = "badge badge-accent";
      badge.textContent = "同步中";
      syncBtn.textContent = "取消同步";
      syncBtn.className = "btn btn-secondary btn-sm";
    } else if (!state.isReady) {
      badge.className = "badge badge-warn";
      badge.textContent = "待配置";
      syncBtn.textContent = "立即同步";
      syncBtn.className = "btn btn-primary btn-sm";
    } else if (ws.error && ws.status === "disabled") {
      badge.className = "badge badge-danger";
      badge.textContent = "监听异常";
      syncBtn.textContent = "立即同步";
      syncBtn.className = "btn btn-primary btn-sm";
    } else if (ws.status === "counting") {
      badge.className = "badge badge-accent";
      badge.textContent = `${ws.remaining_secs}s 后同步`;
      syncBtn.textContent = "立即同步";
      syncBtn.className = "btn btn-primary btn-sm";
    } else {
      badge.className = "badge badge-ok";
      badge.textContent = cfg.watch_enabled && ws.status !== "disabled" ? "监听中" : "就绪";
      syncBtn.textContent = "立即同步";
      syncBtn.className = "btn btn-primary btn-sm";
    }
    syncBtn.disabled = !state.isSyncing && !state.isReady;

    // 状态标签
    const cryptPill = $("pill-crypt");
    cryptPill.textContent = cfg.crypt_enabled
      ? cfg.crypt_password
        ? "端到端加密：已启用"
        : "端到端加密：缺少密码"
      : "端到端加密：未开启";
    cryptPill.className = cfg.crypt_enabled ? (cfg.crypt_password ? "meta-pill ok" : "meta-pill warn") : "meta-pill";

    const watchPill = $("pill-watch");
    const watchErrorPill = $("pill-watch-error");
    watchErrorPill.classList.toggle("hidden", !ws.error || !cfg.watch_enabled);
    watchErrorPill.textContent = ws.status === "disabled" ? "目录监听失败" : "部分目录监听失败";
    watchErrorPill.title = ws.error || "";
    if (!cfg.watch_enabled) {
      watchPill.textContent = "变更监听：已关闭";
      watchPill.className = "meta-pill";
      skipBtn.classList.add("hidden");
    } else if (ws.status === "counting") {
      watchPill.textContent = `检测到 ${ws.last_file || "文件改动"} · ${ws.remaining_secs}s 后同步`;
      watchPill.className = "meta-pill ok";
      skipBtn.classList.remove("hidden");
    } else {
      watchPill.textContent = ws.status === "disabled" ? "变更监听：待命" : `变更监听：防抖 ${cfg.debounce_seconds}s`;
      watchPill.className = ws.status === "disabled" ? "meta-pill" : "meta-pill ok";
      skipBtn.classList.add("hidden");
    }

    const periodicPill = $("pill-periodic");
    periodicPill.textContent =
      cfg.sync_interval_minutes > 0 ? `定时周期：每 ${cfg.sync_interval_minutes} 分钟` : "定时周期：关闭";
    periodicPill.className = cfg.sync_interval_minutes > 0 ? "meta-pill ok" : "meta-pill";

    const rcPill = $("pill-rclone");
    const ri = state.rcloneInfo;
    if (!ri) {
      rcPill.textContent = "内核检测中...";
      rcPill.className = "meta-pill";
    } else if (!ri.found) {
      rcPill.textContent = "未找到 rclone 内核";
      rcPill.className = "meta-pill warn";
    } else if (ri.warning) {
      rcPill.textContent = `rclone v${ri.version || "?"} (偏旧)`;
      rcPill.className = "meta-pill warn";
    } else {
      rcPill.textContent = `rclone v${ri.version || "未知"}`;
      rcPill.className = "meta-pill ok";
    }

    // 同步进度
    const box = $("progress-box");
    const prog = state.progress;
    if (state.isSyncing && prog) {
      box.classList.remove("hidden");
      const pct = Math.max(0, Math.min(100, Number(prog.percent) || 0));
      $("prog-title").textContent = `${prog.target_name} · ${prog.trigger}`;
      $("prog-pct").textContent = `${pct.toFixed(0)}%`;
      $("prog-fill").style.width = `${pct.toFixed(1)}%`;
      $("prog-file").textContent = prog.current_file || "正在对比文件差异...";
      const bytesText =
        prog.total_bytes > 0 ? `${formatBytes(prog.bytes)} / ${formatBytes(prog.total_bytes)}` : `${prog.transfers}/${prog.total_transfers} 文件`;
      $("prog-stats").textContent = `${bytesText} · ${formatBytes(prog.speed)}/s`;
    } else if (state.isSyncing) {
      box.classList.remove("hidden");
      $("prog-title").textContent = "正在初始化同步任务...";
      $("prog-pct").textContent = "...";
      $("prog-fill").style.width = "12%";
      $("prog-file").textContent = "正在连接并扫描差异";
      $("prog-stats").textContent = "";
    } else {
      box.classList.add("hidden");
    }

    // 还原入口与入门提示
    $("btn-open-restore").disabled = !cfg.targets || cfg.targets.length === 0;
    $("onboarding-hint")?.classList.toggle("hidden", !!state.isReady);
    for (const button of $("folders-container").querySelectorAll("[data-action=sync]")) {
      button.disabled = state.isSyncing || !state.isReady || button.dataset.routed !== "true";
    }
  }

  function folderName(localDir) {
    return localDir.trim().replace(/[\\/]+$/, "").split(/[\\/]/).pop().trim();
  }

  function cleanSubdir(raw) {
    const segment = raw.replace(/[\\/:*?"<>|\u0000-\u001f\u007f-\u009f]/g, "").replace(/\.\./g, "").replace(/^[. ]+|[. ]+$/g, "");
    return /^(CON|PRN|AUX|NUL|(?:COM|LPT)[1-9¹²³])$/i.test(segment.split(".")[0].trimEnd()) ? `_${segment}` : segment;
  }

  function isAbsoluteFolder(value) {
    return /^(?:[a-z]:[\\/]|[\\/]{2}[^\\/]+[\\/][^\\/]+)/i.test(value) ||
      (!/Windows/i.test(navigator.userAgent) && value.startsWith("/"));
  }

  function localPathKey(value) {
    const windows = /Windows/i.test(navigator.userAgent);
    const normalized = (windows ? value.replace(/\\/g, "/") : value).replace(/\/+$/, "");
    const parts = [];
    for (const segment of normalized.split("/")) {
      if (segment === ".." && parts.at(-1) && !parts.at(-1).endsWith(":")) parts.pop();
      else if (segment !== ".") parts.push(segment);
    }
    const key = parts.join("/");
    return windows ? key.toLowerCase() : key;
  }

  function folderMatches(folder, target) {
    if (!target?.enabled || (folder.target_ids.length && !folder.target_ids.includes(target.id))) return false;
    const protocol = target.protocol.trim();
    if (protocol === "webdav") return !!target.options.url?.trim();
    if (protocol === "sftp" || protocol === "ftp") return !!target.options.host?.trim();
    if (protocol === "local" || protocol === "s3") return !!target.remote_dir.trim();
    return !!protocol && (!!target.remote_dir.trim() || Object.keys(target.options).length > 0);
  }

  function renderFolders() {
    const cfg = state.config;
    if (!cfg) return;
    $("folders-count").textContent = cfg.folders.length;
    for (const [id, dashboard] of [["folders-container", true], ["set-folders-list", false]]) {
      $(id).innerHTML = cfg.folders.map((folder) => {
        const scope = folder.target_ids.length
          ? cfg.targets.filter((target) => folder.target_ids.includes(target.id)).map((target) => target.name).join("、")
          : "全部已启用目标";
        const routed = folder.enabled && isAbsoluteFolder(folder.local_dir) && !!cleanSubdir(folder.remote_subdir) && cfg.targets.some((target) => folderMatches(folder, target));
        return `<div class="mini-row folder-row" data-folder-id="${esc(folder.id)}">
          <input type="checkbox" data-action="toggle" aria-label="启用 ${esc(folder.name)}" ${folder.enabled ? "checked" : ""} />
          <div class="folder-info">
            <div class="folder-heading">
              <strong>${esc(folder.name)}</strong>
              <span class="tag">云端: /${esc(folder.remote_subdir)}</span>
              <span class="tag">${esc(scope || "未匹配目标")}</span>
            </div>
            <div class="folder-path" title="${esc(folder.local_dir)}">${esc(folder.local_dir)}</div>
          </div>
          <div class="folder-actions">
            ${dashboard ? `<button class="btn btn-secondary btn-xs" data-action="open" type="button">打开</button>
            <button class="btn btn-secondary btn-xs" data-action="sync" data-routed="${routed}" type="button" ${!routed || state.isSyncing || !state.isReady ? "disabled" : ""}>同步</button>` : ""}
            <button class="btn btn-secondary btn-xs" data-action="edit" type="button">编辑</button>
            <button class="btn btn-ghost btn-xs" data-action="delete" type="button">删除</button>
          </div>
        </div>`;
      }).join("") || '<button class="btn btn-ghost btn-sm folder-empty" data-action="add" type="button">+ 添加第一个同步文件夹</button>';
    }
  }

  function folderEditorTargetIds() {
    return $("fld-target-all").checked ? [] : Array.from($("fld-target-list").querySelectorAll("input:checked"), (input) => input.value);
  }

  function updateFolderPreview() {
    const specific = $("fld-target-selected").checked;
    $("fld-target-list").classList.toggle("hidden", !specific);
    const targetIds = folderEditorTargetIds();
    const target = state.config.targets.find((item) => specific ? targetIds.includes(item.id) : item.enabled);
    const localDir = $("fld-local-dir").value.trim();
    const localTail = folderName(localDir);
    const rawSubdir = $("fld-remote-subdir").value.trim();
    const subdir = cleanSubdir(rawSubdir);
    const base = target ? formatDestination(target).replace(/\/+$/, "") : "<目标远端>";
    const srcLabel = localTail ? `本地 .../${localTail}/*` : "本地文件夹/*";
    const dstLabel = subdir ? `${base}/files/${subdir}/*` : `${base}/files/<云端文件夹名>/*`;
    $("fld-remote-preview").textContent = `映射：${srcLabel} → ${dstLabel}`;

    const editor = state.folderEditor;
    if (editor) {
      const others = state.config.folders.filter((item) => item.id !== editor.folder?.id);
      const dup = subdir && rawSubdir === subdir && others.some((item) => item.remote_subdir.toLowerCase() === subdir.toLowerCase());
      const error = $("folder-error");
      if (dup) {
        error.textContent = `云端文件夹名「${subdir}」已被其他配置使用，请手动修改为好区分的名称。`;
        error.classList.remove("hidden");
      } else if (error.textContent.includes("已被其他配置使用")) {
        error.classList.add("hidden");
      }
    }
  }

  function openFolderEditor(folder) {
    const returnView = state.activeView === "settings" ? "settings" : "dashboard";
    state.folderEditor = { folder, returnView };
    $("folder-error").textContent = "";
    $("folder-error").classList.add("hidden");
    $("btn-folder-back").textContent = returnView === "settings" ? "← 返回设置" : "← 返回总览";
    $("folder-editor-title").textContent = folder ? "编辑文件夹" : "添加文件夹";
    $("fld-local-dir").value = folder?.local_dir || "";
    $("fld-name").value = folder?.name || "";
    $("fld-remote-subdir").value = folder?.remote_subdir || "";
    const targetIds = folder?.target_ids || [];
    $("fld-target-all").checked = !targetIds.length;
    $("fld-target-selected").checked = !!targetIds.length;
    $("fld-target-list").innerHTML = state.config.targets.map((target) =>
      `<label class="switch-inline"><input type="checkbox" value="${esc(target.id)}" ${targetIds.includes(target.id) ? "checked" : ""} /> ${esc(target.name)}${target.enabled ? "" : "（已停用）"}</label>`
    ).join("") || '<div class="muted text-xs">还没有存储目标</div>';
    updateFolderPreview();
    switchView("folder");
  }

  async function leaveFolderEditor() {
    const editor = state.folderEditor;
    if (!editor || $("btn-fld-save").disabled) return;
    const { folder, returnView } = editor;
    const changed = $("fld-local-dir").value !== (folder?.local_dir || "") ||
      $("fld-name").value !== (folder?.name || "") ||
      $("fld-remote-subdir").value !== (folder?.remote_subdir || "") ||
      $("fld-target-selected").checked !== !!folder?.target_ids.length ||
      folderEditorTargetIds().sort().join("\0") !== (folder?.target_ids || []).slice().sort().join("\0");
    if (changed && !await confirmDialog("放弃尚未保存的文件夹设置吗？", { title: "放弃更改", kind: "warning" })) return;
    state.folderEditor = null;
    switchView(returnView);
  }

  async function saveFolderEditor() {
    const { folder, returnView } = state.folderEditor;
    const others = state.config.folders.filter((item) => item.id !== folder?.id);
    const localDir = $("fld-local-dir").value.trim();
    const rawSubdir = $("fld-remote-subdir").value.trim();
    const subdir = cleanSubdir(rawSubdir);
    const name = $("fld-name").value.trim() || subdir || folderName(localDir);
    const targetIds = folderEditorTargetIds();
    const error = $("folder-error");
    const invalid =
      !isAbsoluteFolder(localDir) ? "请输入本地文件夹的绝对路径。" :
      others.some((item) => localPathKey(item.local_dir) === localPathKey(localDir)) ? "该本地路径已添加。" :
      !rawSubdir ? "请填写云端文件夹名映射。" :
      !subdir || rawSubdir !== subdir ? "云端文件夹名只能是单层目录名，不能包含斜杠、连续点或非法字符。" :
      others.some((item) => item.remote_subdir.toLowerCase() === subdir.toLowerCase()) ? `云端文件夹名「${subdir}」已被其他配置使用，请手动修改为好区分的名称。` :
      $("fld-target-selected").checked && !targetIds.length ? "请至少勾选一个存储目标。" : "";
    error.textContent = invalid;
    error.classList.toggle("hidden", !invalid);
    if (invalid) return;
    const button = $("btn-fld-save");
    button.disabled = true;
    try {
      if (folder && subdir !== folder.remote_subdir) {
        const message = "更换云端子目录后，原位置的已有备份不会自动移动。请确认新位置的内容可以按当前同步模式更新。继续吗？";
        if (!await confirmDialog(message, { title: "更改云端备份位置", kind: "warning" })) return;
      }
      const saved = { id: folder?.id || "", name, local_dir: localDir, remote_subdir: subdir, enabled: folder?.enabled ?? true, target_ids: targetIds };
      const previous = state.config.folders;
      state.config.folders = folder ? previous.map((item) => item.id === folder.id ? saved : item) : [...previous, saved];
      if (!await persistConfigImmediate()) {
        state.config.folders = previous;
        error.textContent = "保存失败，请重试。当前填写内容已保留。";
        error.classList.remove("hidden");
        return;
      }
      state.folderEditor = null;
      switchView(returnView);
    } finally {
      button.disabled = false;
    }
  }

  function renderBisyncBar() {
    const cfg = state.config;
    const bar = $("bisync-bar");
    if (!cfg || !cfg.targets || cfg.targets.length === 0) {
      bar.classList.add("hidden");
      return;
    }
    bar.classList.remove("hidden");
    $("dash-bisync-toggle").checked = !!cfg.bisync_enabled;
    $("dash-bisync-auto").checked = !!cfg.bisync_auto;
    $("dash-bisync-auto").disabled = !cfg.bisync_enabled;

    const sel = $("dash-bisync-target");
    const sig = cfg.targets.map((t) => `${t.id}\0${t.name}\0${t.protocol}`).join("\n");
    if (sel.dataset.sig !== sig) {
      sel.innerHTML = cfg.targets
        .map((t) => `<option value="${esc(t.id)}">${esc(t.name)} (${esc(t.protocol)})</option>`)
        .join("");
      sel.dataset.sig = sig;
    }
    if (cfg.bisync_target_id && cfg.targets.some((t) => t.id === cfg.bisync_target_id)) {
      sel.value = cfg.bisync_target_id;
    } else if (cfg.targets[0]) {
      sel.value = cfg.targets[0].id;
    }
    const primary = cfg.targets.find((target) => target.id === cfg.bisync_target_id);
    $("btn-run-bisync").disabled = !cfg.bisync_enabled || !state.isReady || state.isSyncing ||
      !cfg.folders.some((folder) => folder.enabled && isAbsoluteFolder(folder.local_dir) && !!cleanSubdir(folder.remote_subdir) && folderMatches(folder, primary));
  }

  function renderTargets() {
    const cfg = state.config;
    if (!cfg) return;
    const list = cfg.targets || [];
    $("targets-count").textContent = String(list.length);
    const box = $("targets-container");

    if (list.length === 0) {
      box.innerHTML = `
        <div class="empty-box">
          <div>还没有配置云端或本地同步目标</div>
          <div style="margin-top:8px">
            <button class="btn btn-primary btn-sm" id="btn-empty-add" type="button">+ 添加第一个存储目标</button>
          </div>
        </div>
      `;
      $("btn-empty-add")?.addEventListener("click", () => openTargetEditor(null));
      return;
    }

    box.innerHTML = list
      .map((t) => {
        const tr = state.targetTestCache[t.id];
        const testHtml = tr
          ? `<div class="alert ${tr.ok ? "alert-ok" : "alert-danger"}">${esc(tr.message)}</div>`
          : "";
        return `
          <div class="target-card ${t.enabled ? "" : "disabled"}" data-id="${esc(t.id)}">
            <div class="target-card-top">
              <div>
                <div class="target-name">${esc(t.name)}</div>
                <div class="target-dest">${esc(formatDestination(t))}</div>
              </div>
              <input type="checkbox" class="tgt-enable-chk" data-id="${esc(t.id)}" ${t.enabled ? "checked" : ""} title="启用或停用该目标" />
            </div>
            <div class="target-tags">
              <span class="tag">${esc(t.protocol.toUpperCase())}</span>
              <span class="tag">${esc(MODE_LABEL[t.sync_mode] || t.sync_mode)}</span>
              ${cfg.bisync_enabled && cfg.bisync_target_id === t.id ? '<span class="tag" style="color:var(--accent)">双向主盘</span>' : ""}
            </div>
            ${testHtml}
            <div class="target-actions">
              <div class="target-btns">
                <button class="btn btn-secondary btn-xs act-test" data-id="${esc(t.id)}" type="button">测试</button>
                <button class="btn btn-secondary btn-xs act-sync" data-id="${esc(t.id)}" type="button">同步</button>
                <button class="btn btn-secondary btn-xs act-restore" data-id="${esc(t.id)}" type="button">还原</button>
              </div>
              <div class="target-btns">
                <button class="btn btn-ghost btn-xs act-edit" data-id="${esc(t.id)}" type="button">编辑</button>
                <button class="btn btn-danger-ghost btn-xs act-del" data-id="${esc(t.id)}" type="button">删除</button>
              </div>
            </div>
          </div>
        `;
      })
      .join("");

    box.querySelectorAll(".tgt-enable-chk").forEach((el) => {
      el.addEventListener("change", (e) => {
        const id = e.currentTarget.dataset.id;
        const tgt = state.config.targets.find((x) => x.id === id);
        if (tgt) {
          tgt.enabled = e.currentTarget.checked;
          persistConfigImmediate();
          renderTargets();
        }
      });
    });

    box.querySelectorAll(".act-test").forEach((el) => {
      el.addEventListener("click", async (e) => {
        const id = e.currentTarget.dataset.id;
        const tgt = state.config.targets.find((x) => x.id === id);
        if (!tgt) return;
        state.targetTestCache[id] = { ok: true, message: "正在测试连接..." };
        renderTargets();
        try {
          const res = await invoke("test_connection", { config: state.config, target: tgt });
          state.targetTestCache[id] = res;
        } catch (err) {
          state.targetTestCache[id] = { ok: false, message: String(err) };
        }
        renderTargets();
      });
    });

    box.querySelectorAll(".act-sync").forEach((el) => {
      el.addEventListener("click", (e) => {
        invoke("sync_single_target", { targetId: e.currentTarget.dataset.id }).catch(showToast);
      });
    });

    box.querySelectorAll(".act-restore").forEach((el) => {
      el.addEventListener("click", (e) => openRestoreView(e.currentTarget.dataset.id));
    });

    box.querySelectorAll(".act-edit").forEach((el) => {
      el.addEventListener("click", (e) => {
        const tgt = state.config.targets.find((x) => x.id === e.currentTarget.dataset.id);
        if (tgt) openTargetEditor(tgt);
      });
    });

    box.querySelectorAll(".act-del").forEach((el) => {
      el.addEventListener("click", (e) => {
        const id = e.currentTarget.dataset.id;
        delete state.targetTestCache[id];
        state.config.targets = state.config.targets.filter((x) => x.id !== id);
        if (state.config.bisync_target_id === id) {
          state.config.bisync_target_id = null;
          state.config.bisync_enabled = false;
        }
        persistConfigImmediate();
        renderAllMain();
      });
    });
  }

  function renderHistory() {
    const list = state.history || [];
    $("history-count").textContent = String(list.length);
    const box = $("history-container");

    if (list.length === 0) {
      box.innerHTML = `<div class="empty-box">暂无同步记录</div>`;
      return;
    }

    const badgeMap = {
      success: ['badge-ok', '成功'],
      warning: ['badge-warn', '部分异常'],
      error: ['badge-danger', '失败'],
      cancelled: ['badge-muted', '已取消'],
    };

    box.innerHTML = list
      .map((rec) => {
        const [cls, label] = badgeMap[rec.status] || ['badge-muted', rec.status];
        const expanded = state.expandedHistoryIds.has(rec.id);
        const errBtn = rec.error_detail
          ? `<button class="btn btn-ghost btn-xs act-toggle-err" data-id="${esc(rec.id)}" type="button">${expanded ? "收起日志" : "查看日志"}</button>`
          : "";
        const errPre =
          rec.error_detail && expanded
            ? `<div class="error-pre">${esc(rec.error_detail)}</div>`
            : "";
        return `
          <div class="history-item">
            <div class="history-top">
              <div class="history-title">
                <span class="badge ${cls}">${esc(label)}</span>
                <span>${esc(rec.target_name)}</span>
                <span class="tag">${esc(rec.trigger)}</span>
                <span class="tag">${esc(rec.mode)}</span>
              </div>
              <span class="muted text-xs">${esc(rec.timestamp)}</span>
            </div>
            <div class="history-summary">${esc(rec.summary)}</div>
            <div class="history-meta">
              <span>传输 ${rec.transferred_files} · 归档/移除 ${rec.deleted_or_archived} · 校验 ${rec.checked_files} · 流量 ${formatBytes(rec.transferred_bytes)} · 耗时 ${formatDuration(rec.duration_ms)}</span>
              ${errBtn}
            </div>
            ${errPre}
          </div>
        `;
      })
      .join("");

    box.querySelectorAll(".act-toggle-err").forEach((el) => {
      el.addEventListener("click", (e) => {
        const id = e.currentTarget.dataset.id;
        if (state.expandedHistoryIds.has(id)) {
          state.expandedHistoryIds.delete(id);
        } else {
          state.expandedHistoryIds.add(id);
        }
        renderHistory();
      });
    });
  }

  function renderAllMain() {
    renderFolders();
    renderStatusAndProgress();
    renderBisyncBar();
    renderTargets();
    renderHistory();
  }

  // 设置页
  function renderRcloneProbeStatus() {
    const el = $("rclone-probe-status");
    const ri = state.rcloneInfo;
    if (!ri) {
      el.textContent = "";
      el.className = "probe-status muted text-xs";
      return;
    }
    if (!ri.found) {
      el.textContent = ri.warning || "未找到 rclone 可执行文件";
      el.className = "probe-status err text-xs";
      return;
    }
    const verText = ri.version ? `v${ri.version}` : "未知版本";
    if (ri.warning) {
      el.textContent = `已定位 (${verText}): ${ri.resolved_path} — ${ri.warning}`;
      el.className = "probe-status warn text-xs";
    } else {
      el.textContent = `已就绪 (rclone ${verText}): ${ri.resolved_path}`;
      el.className = "probe-status ok text-xs";
    }
  }

  function renderSettingsTargetsMiniList() {
    const cfg = state.config;
    const list = (cfg && cfg.targets) || [];
    const box = $("set-targets-list");
    if (list.length === 0) {
      box.innerHTML = `<div class="muted text-xs" style="padding:4px 2px">暂无存储目标，点击右上角添加或从 rclone.conf 导入。</div>`;
      return;
    }
    box.innerHTML = list
      .map(
        (t) => `
        <div class="mini-row">
          <div style="min-width:0">
            <div style="font-weight:600">${esc(t.name)} <span class="tag">${esc(t.protocol)}</span></div>
            <div class="muted text-xs" style="word-break:break-all">${esc(formatDestination(t))}</div>
          </div>
          <div class="input-row">
            <input type="checkbox" class="set-tgt-enable" data-id="${esc(t.id)}" ${t.enabled ? "checked" : ""} />
            <button class="btn btn-ghost btn-xs set-tgt-edit" data-id="${esc(t.id)}" type="button">编辑</button>
            <button class="btn btn-danger-ghost btn-xs set-tgt-del" data-id="${esc(t.id)}" type="button">删除</button>
          </div>
        </div>
      `
      )
      .join("");

    box.querySelectorAll(".set-tgt-enable").forEach((el) => {
      el.addEventListener("change", (e) => {
        const tgt = state.config.targets.find((x) => x.id === e.currentTarget.dataset.id);
        if (tgt) {
          tgt.enabled = e.currentTarget.checked;
          persistConfigImmediate();
          renderTargets();
        }
      });
    });
    box.querySelectorAll(".set-tgt-edit").forEach((el) => {
      el.addEventListener("click", (e) => {
        const tgt = state.config.targets.find((x) => x.id === e.currentTarget.dataset.id);
        if (tgt) openTargetEditor(tgt);
      });
    });
    box.querySelectorAll(".set-tgt-del").forEach((el) => {
      el.addEventListener("click", (e) => {
        const id = e.currentTarget.dataset.id;
        delete state.targetTestCache[id];
        state.config.targets = state.config.targets.filter((x) => x.id !== id);
        if (state.config.bisync_target_id === id) {
          state.config.bisync_target_id = null;
          state.config.bisync_enabled = false;
        }
        persistConfigImmediate();
        renderSettingsTargetsMiniList();
        renderAllMain();
      });
    });
  }

  function populateSettingsView() {
    const cfg = state.config;
    if (!cfg) return;
    $("settings-data-dir").textContent = `配置目录: ${state.dataDir}`;
    $("settings-error-box").classList.add("hidden");
    $("set-import-msg").classList.add("hidden");

    renderFolders();
    $("set-launch-sync").checked = !!cfg.auto_sync_on_launch;
    $("set-minimize-tray").checked = !!cfg.minimize_to_tray;
    $("set-autostart").checked = !!state.autostart;
    $("set-watch-enabled").checked = !!cfg.watch_enabled;
    $("set-debounce").value = String(cfg.debounce_seconds ?? 20);
    $("set-interval").value = String(cfg.sync_interval_minutes ?? 0);
    $("set-retention").value = String(cfg.archive_retention_days ?? 30);
    $("set-history-limit").value = String(cfg.max_history_records ?? 50);

    $("set-crypt-enabled").checked = !!cfg.crypt_enabled;
    $("set-crypt-pass").value = cfg.crypt_password || "";
    $("set-crypt-salt").value = cfg.crypt_salt || "";
    $("crypt-fields-wrap").classList.toggle("hidden", !cfg.crypt_enabled);

    $("set-low-memory").checked = !!cfg.webview_low_memory;
    $("btn-rebuild-win").classList.toggle("hidden", cfg.webview_low_memory === state.initialLowMemory);
    $("set-rclone-path").value = cfg.rclone_path || "";
    $("set-theme").value = cfg.theme || "system";

    renderRcloneProbeStatus();
    renderSettingsTargetsMiniList();
  }

  function switchView(viewName) {
    if (state.activeView === "settings" && viewName !== "settings" && state.saveTimer) {
      void flushSave();
    }
    state.activeView = viewName;

    const views = {
      dashboard: "view-dashboard",
      settings: "view-settings",
      target: "view-target",
      folder: "view-folder",
      restore: "view-restore",
      guide: "view-guide",
    };
    Object.entries(views).forEach(([key, elId]) => {
      $(elId).classList.toggle("hidden", key !== viewName);
    });

    $("topbar-nav").classList.toggle("hidden", viewName === "target" || viewName === "folder");
    $("btn-nav-dashboard").classList.toggle("active", viewName === "dashboard");
    $("btn-open-restore").classList.toggle("active", viewName === "restore");
    $("btn-open-settings").classList.toggle("active", viewName === "settings");
    $("btn-open-guide").classList.toggle("active", viewName === "guide");

    if (viewName === "settings") {
      populateSettingsView();
    }
    window.scrollTo(0, 0);
  }

  // 允许先保存部分设置，后续再补齐。
  function setAutosavePill(saving, customText) {
    const pill = $("autosave-pill");
    pill.textContent = customText || (saving ? "正在保存..." : "已自动保存");
    pill.classList.toggle("saving", !!saving);
  }

  async function flushSave() {
    if (state.saveTimer) {
      clearTimeout(state.saveTimer);
      state.saveTimer = null;
    }
    if (!state.config) return;
    const seq = ++state.saveSeq;
    const revAtStart = state.configRev;
    setAutosavePill(true);
    try {
      const payload = await invoke("save_settings", { config: state.config });
      if (seq !== state.saveSeq) return;
      state.history = payload.history;
      state.isReady = payload.is_ready;
      state.rcloneInfo = payload.rclone_info;
      if (revAtStart === state.configRev) {
        state.config = payload.config;
        setAutosavePill(false);
      }
      $("settings-error-box").classList.add("hidden");
      renderFolders();
      renderStatusAndProgress();
      renderBisyncBar();
      renderTargets();
      renderHistory();
      renderRcloneProbeStatus();
      return true;
    } catch (err) {
      if (seq !== state.saveSeq) return;
      setAutosavePill(false, "保存失败");
      $("settings-error-box").textContent = String(err);
      $("settings-error-box").classList.remove("hidden");
      showToast(`保存配置失败: ${err}`);
      return false;
    }
  }

  function scheduleAutoSave() {
    state.configRev++;
    setAutosavePill(true);
    if (state.saveTimer) clearTimeout(state.saveTimer);
    state.saveTimer = setTimeout(() => {
      void flushSave();
    }, 350);
  }

  function persistConfigImmediate() {
    state.configRev++;
    return flushSave();
  }

  // 存储目标编辑页
  async function ensureProvidersLoaded() {
    if (state.providers.length > 0 || state.providersLoading) return;
    state.providersLoading = true;
    try {
      state.providers = await invoke("list_providers");
    } catch (err) {
      // 内核未就绪时，仍保留常用协议表单。
      console.warn("list_providers failed:", err);
    } finally {
      state.providersLoading = false;
    }
  }

  function openTargetEditor(existingTarget) {
    const draft = existingTarget
      ? JSON.parse(JSON.stringify(existingTarget))
      : {
          id: `tgt_${Date.now()}`,
          name: "新建存储目标",
          enabled: true,
          protocol: "webdav",
          remote_dir: "RcloneFlash",
          sync_mode: "sync_mirror",
          options: { vendor: "other" },
        };
    state.editor.isNew = !existingTarget;
    state.editor.draft = draft;
    state.editor.modeTab = ["webdav", "s3", "sftp", "local"].includes(draft.protocol) ? draft.protocol : "__more__";
    state.editor.providerQuery = "";
    state.editor.showAdvanced = false;
    state.editor.revealedKeys = new Set();
    state.editor.authorizing = false;
    state.editor.authCanceled = false;
    state.editor.authSeq++;
    state.editor.testSeq++;

    state.targetReturnView = state.activeView === "settings" ? "settings" : "dashboard";
    $("btn-target-back").textContent = state.targetReturnView === "settings" ? "← 返回设置" : "← 返回总览";

    $("target-modal-title").textContent = existingTarget ? "编辑存储目标" : "添加存储目标";
    $("target-form-error").classList.add("hidden");
    $("tgt-test-result").classList.add("hidden");
    $("tgt-name").value = draft.name || "";
    $("tgt-remote-dir").value = draft.remote_dir ?? "";
    $("tgt-provider-search").value = "";

    switchView("target");
    renderTargetEditorBody();

    void ensureProvidersLoaded().then(() => {
      if (state.activeView === "target") {
        renderTargetEditorBody();
      }
    });
  }

  function renderOptionInputRow(optKey, meta) {
    const draft = state.editor.draft;
    const opts = draft.options || {};
    const curVal = opts[optKey] ?? meta.defaultVal ?? "";
    const revealed = state.editor.revealedKeys.has(optKey);

    if (meta.type === "select") {
      const optionsHtml = meta.options
        .map(([v, label]) => `<option value="${esc(v)}" ${curVal === v ? "selected" : ""}>${esc(label)}</option>`)
        .join("");
      return `
        <div class="field">
          <label>${esc(meta.label)}</label>
          <select class="tgt-opt-input" data-key="${esc(optKey)}">${optionsHtml}</select>
          ${meta.help ? `<div class="muted text-xs">${esc(meta.help)}</div>` : ""}
        </div>
      `;
    }

    const inputType = meta.password && !revealed ? "password" : "text";
    const toggleBtn = meta.password
      ? `<button class="btn btn-ghost btn-xs tgt-opt-reveal" data-key="${esc(optKey)}" type="button">${revealed ? "隐藏" : "显示"}</button>`
      : "";
    const browseBtn = meta.browseFile
      ? `<button class="btn btn-secondary btn-xs tgt-opt-browse-file" data-key="${esc(optKey)}" type="button">选文件</button>`
      : "";

    return `
      <div class="field">
        <label>${esc(meta.label)}${meta.required ? ' <span style="color:var(--danger)">*</span>' : ""}</label>
        <div class="input-row">
          <input type="${inputType}" class="tgt-opt-input" data-key="${esc(optKey)}" value="${esc(curVal)}" placeholder="${esc(meta.placeholder || "")}" />
          ${toggleBtn}
          ${browseBtn}
        </div>
        ${meta.help ? `<div class="muted text-xs">${esc(meta.help)}</div>` : ""}
      </div>
    `;
  }

  function bindTargetOptionEvents(container) {
    const draft = state.editor.draft;
    container.querySelectorAll(".tgt-opt-input").forEach((el) => {
      const evtName = el.tagName === "SELECT" ? "change" : "input";
      el.addEventListener(evtName, (e) => {
        const k = e.currentTarget.dataset.key;
        const v = e.currentTarget.value;
        if (!draft.options) draft.options = {};
        if (v === "") {
          delete draft.options[k];
        } else {
          draft.options[k] = v;
        }
      });
    });

    container.querySelectorAll(".tgt-opt-reveal").forEach((el) => {
      el.addEventListener("click", (e) => {
        const k = e.currentTarget.dataset.key;
        if (state.editor.revealedKeys.has(k)) state.editor.revealedKeys.delete(k);
        else state.editor.revealedKeys.add(k);
        renderTargetOptionsSection();
      });
    });

    container.querySelectorAll(".tgt-opt-browse-file").forEach((el) => {
      el.addEventListener("click", async (e) => {
        const k = e.currentTarget.dataset.key;
        try {
          const picked = await openDialog({ directory: false, multiple: false, title: "选择文件" });
          if (typeof picked === "string" && picked) {
            if (!draft.options) draft.options = {};
            draft.options[k] = picked;
            renderTargetOptionsSection();
          }
        } catch (err) {
          showToast(String(err));
        }
      });
    });
  }

  function renderTargetOptionsSection() {
    const draft = state.editor.draft;
    const mainBox = $("tgt-options-container");
    const advWrap = $("tgt-advanced-wrap");
    const advBox = $("tgt-advanced-container");
    const oauthBox = $("tgt-oauth-box");

    if (draft.protocol === "local") {
      oauthBox.classList.add("hidden");
      advWrap.classList.add("hidden");
      mainBox.innerHTML = `
        <div class="field">
          <label>本地 / 移动硬盘同步目标路径</label>
          <div class="input-row">
            <input id="tgt-local-dest-mirror" type="text" value="${esc(draft.remote_dir || "")}" placeholder="例如：D:\\Backup\\MyFiles" />
            <button id="btn-tgt-browse-local" class="btn btn-secondary btn-sm" type="button">浏览文件夹</button>
          </div>
        </div>
      `;
      $("tgt-local-dest-mirror")?.addEventListener("input", (e) => {
        draft.remote_dir = e.currentTarget.value;
        $("tgt-remote-dir").value = e.currentTarget.value;
      });
      $("btn-tgt-browse-local")?.addEventListener("click", async () => {
        try {
          const picked = await openDialog({ directory: true, multiple: false, title: "选择本地目标备份文件夹" });
          if (typeof picked === "string" && picked) {
            draft.remote_dir = picked;
            $("tgt-remote-dir").value = picked;
            $("tgt-local-dest-mirror").value = picked;
          }
        } catch (err) {
          showToast(String(err));
        }
      });
      return;
    }

    const quick = QUICK_FIELDS[draft.protocol];
    if (quick && state.editor.modeTab !== "__more__") {
      oauthBox.classList.add("hidden");
      advWrap.classList.add("hidden");
      mainBox.innerHTML = quick.map((f) => renderOptionInputRow(f.key, f)).join("");
      bindTargetOptionEvents(mainBox);
      return;
    }

    const provider = state.providers.find((p) => p.Name === draft.protocol);
    if (!provider) {
      oauthBox.classList.add("hidden");
      advWrap.classList.add("hidden");
      mainBox.innerHTML = state.providersLoading
        ? `<div class="muted text-xs">正在从 rclone 读取协议参数定义...</div>`
        : `<div class="muted text-xs">未找到该协议的详细定义（请确认已正确定位 rclone 可执行文件）</div>`;
      return;
    }

    oauthBox.classList.toggle("hidden", !provider.has_oauth);
    $("btn-tgt-oauth").disabled = state.editor.authorizing;
    $("btn-tgt-oauth").textContent = state.editor.authorizing ? "正在等待浏览器完成授权..." : "浏览器授权";
    $("btn-tgt-oauth-cancel").classList.toggle("hidden", !state.editor.authorizing);

    const opts = provider.Options || [];
    const basicOpts = opts.filter((o) => !o.Advanced);
    const advOpts = opts.filter((o) => o.Advanced);

    mainBox.innerHTML = basicOpts
      .map((o) =>
        renderOptionInputRow(o.Name, {
          label: o.Name,
          placeholder: o.DefaultStr ? `默认: ${o.DefaultStr}` : "",
          password: !!o.IsPassword,
          required: !!o.Required,
          help: o.Help,
        })
      )
      .join("");
    bindTargetOptionEvents(mainBox);

    if (advOpts.length > 0) {
      advWrap.classList.remove("hidden");
      $("btn-tgt-advanced").textContent = state.editor.showAdvanced
        ? `收起高级选项 (${advOpts.length})`
        : `展开高级选项 (${advOpts.length})`;
      advBox.classList.toggle("hidden", !state.editor.showAdvanced);
      if (state.editor.showAdvanced) {
        advBox.innerHTML = advOpts
          .map((o) =>
            renderOptionInputRow(o.Name, {
              label: o.Name,
              placeholder: o.DefaultStr ? `默认: ${o.DefaultStr}` : "",
              password: !!o.IsPassword,
              required: !!o.Required,
              help: o.Help,
            })
          )
          .join("");
        bindTargetOptionEvents(advBox);
      }
    } else {
      advWrap.classList.add("hidden");
    }
  }

  function renderTargetEditorBody() {
    const draft = state.editor.draft;
    if (!draft) return;

    document.querySelectorAll("#tgt-proto-tabs .proto-tab").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.proto === state.editor.modeTab);
    });

    const moreBox = $("tgt-more-picker");
    if (state.editor.modeTab === "__more__") {
      moreBox.classList.remove("hidden");
      const q = state.editor.providerQuery.trim().toLowerCase();
      const filtered = state.providers.filter(
        (p) => !q || p.Name.toLowerCase().includes(q) || (p.Description || "").toLowerCase().includes(q)
      );
      const sel = $("tgt-provider-select");
      if (filtered.length > 0) {
        const hasCur = filtered.some((p) => p.Name === draft.protocol);
        sel.innerHTML =
          (hasCur ? "" : `<option value="" disabled selected>-- 请选择协议 (${filtered.length}) --</option>`) +
          filtered
            .map((p) => `<option value="${esc(p.Name)}">${esc(p.Name)} — ${esc(p.Description || "")}</option>`)
            .join("");
        if (hasCur) {
          sel.value = draft.protocol;
        }
        const curP = filtered.find((p) => p.Name === draft.protocol);
        $("tgt-provider-desc").textContent = curP ? curP.Description : "";
      } else {
        sel.innerHTML = `<option value="${esc(draft.protocol)}">${esc(draft.protocol)}</option>`;
        $("tgt-provider-desc").textContent = state.providersLoading ? "正在读取全部协议..." : "无匹配协议";
      }
    } else {
      moreBox.classList.add("hidden");
    }

    renderTargetOptionsSection();

    $("tgt-mode-cards").innerHTML = SYNC_MODES.map(
      (m) => `
      <button type="button" class="mode-card ${draft.sync_mode === m.value ? "active" : ""}" data-mode="${m.value}">
        <div class="mode-card-title">${esc(m.label)}</div>
        <div class="mode-card-desc">${esc(m.desc)}</div>
      </button>
    `
    ).join("");

    $("tgt-mode-cards").querySelectorAll(".mode-card").forEach((el) => {
      el.addEventListener("click", (e) => {
        draft.sync_mode = e.currentTarget.dataset.mode;
        renderTargetEditorBody();
      });
    });
  }

  // 云端还原
  async function loadRestoreFiles(targetId, remoteSubdir = $("restore-folder-select").value) {
    if (!targetId) return;
    const seq = ++state.restore.seq;
    state.restore.targetId = targetId;
    state.restore.remoteSubdir = remoteSubdir;
    state.restore.loading = true;
    state.restore.files = [];
    $("restore-error").classList.add("hidden");
    renderRestoreList();

    try {
      const files = await invoke("list_cloud_files", { targetId, remoteSubdir });
      if (seq !== state.restore.seq) return;
      state.restore.files = files || [];
    } catch (err) {
      if (seq !== state.restore.seq) return;
      $("restore-error").textContent = String(err);
      $("restore-error").classList.remove("hidden");
    } finally {
      if (seq === state.restore.seq) {
        state.restore.loading = false;
        renderRestoreList();
      }
    }
  }

  function renderRestoreList() {
    const box = $("restore-list");
    const stats = $("restore-stats");
    if (state.restore.loading) {
      stats.textContent = "正在读取并解密云端文件列表...";
      box.innerHTML = `<div class="muted" style="padding:20px;text-align:center">正在加载...</div>`;
      return;
    }
    const q = state.restore.query.trim().toLowerCase();
    const filesOnly = state.restore.files.filter((f) => !f.is_dir);
    const filtered = q ? filesOnly.filter((f) => f.path.toLowerCase().includes(q)) : filesOnly;
    const totalBytes = filesOnly.reduce((sum, f) => sum + Math.max(0, f.size), 0);
    stats.textContent = `共 ${filesOnly.length} 个文件，总大小 ${formatBytes(totalBytes)}${q ? `（匹配 ${filtered.length} 项）` : ""}`;

    if (filtered.length === 0) {
      box.innerHTML = `<div class="muted" style="padding:20px;text-align:center">没有找到文件</div>`;
      return;
    }

    const displayLimit = 400;
    const slice = filtered.slice(0, displayLimit);
    box.innerHTML =
      slice
        .map(
          (f) => `
        <div class="restore-row">
          <div class="restore-path">${esc(f.path)}</div>
          <div class="restore-meta">${formatBytes(f.size)}</div>
        </div>
      `
        )
        .join("") +
      (filtered.length > displayLimit
        ? `<div class="muted text-xs" style="padding:10px;text-align:center">已显示前 ${displayLimit} 项，请使用搜索框精确定位剩余 ${filtered.length - displayLimit} 项</div>`
        : "");
  }

  function openRestoreView(initialTargetId) {
    const targets = (state.config && state.config.targets) || [];
    if (targets.length === 0) {
      showToast("请先至少添加一个存储目标");
      return;
    }
    const sel = $("restore-target-select");
    sel.innerHTML = targets.map((t) => `<option value="${esc(t.id)}">${esc(t.name)} (${esc(t.protocol)})</option>`).join("");
    const chosenId =
      initialTargetId && targets.some((t) => t.id === initialTargetId) ? initialTargetId : targets[0].id;
    sel.value = chosenId;
    $("restore-folder-select").innerHTML = '<option value="">全部目录</option>' +
      state.config.folders.filter((folder) => folder.remote_subdir).map((folder) =>
        `<option value="${esc(folder.remote_subdir)}">${esc(folder.name)} · /${esc(folder.remote_subdir)}</option>`
      ).join("");
    $("restore-search").value = "";
    state.restore.query = "";
    switchView("restore");
    void loadRestoreFiles(chosenId);
  }

  function leaveTargetEditor() {
    if (state.editor.authorizing) {
      state.editor.authCanceled = true;
      state.editor.authSeq++;
      invoke("cancel_authorize").catch(() => {});
      state.editor.authorizing = false;
    }
    switchView(state.targetReturnView || "dashboard");
  }

  // 页面事件
  function bindStaticEvents() {
    window.matchMedia?.("(prefers-color-scheme: dark)")?.addEventListener("change", () => {
      if (state.config && state.config.theme === "system") applyTheme("system");
    });

    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && (state.activeView === "restore" || state.activeView === "guide")) {
        switchView("dashboard");
      }
    });

    $("btn-toast-close").addEventListener("click", hideToast);

    $("btn-theme").addEventListener("click", () => {
      if (!state.config) return;
      const order = ["system", "light", "dark"];
      const next = order[(order.indexOf(state.config.theme || "system") + 1) % order.length];
      state.config.theme = next;
      applyTheme(next);
      persistConfigImmediate();
    });

    $("btn-nav-dashboard").addEventListener("click", () => switchView("dashboard"));
    $("btn-open-settings").addEventListener("click", () => switchView("settings"));
    $("btn-open-restore").addEventListener("click", () => openRestoreView(null));
    $("btn-open-guide").addEventListener("click", () => switchView("guide"));
    $("btn-settings-back").addEventListener("click", () => switchView("dashboard"));
    $("btn-guide-back").addEventListener("click", () => switchView("dashboard"));
    $("btn-guide-go-settings").addEventListener("click", () => switchView("settings"));
    $("btn-guide-go-target").addEventListener("click", () => openTargetEditor(null));
    $("btn-onboarding-guide").addEventListener("click", () => switchView("guide"));
    $("btn-onboarding-setup").addEventListener("click", () => switchView("settings"));
    $("btn-target-back").addEventListener("click", leaveTargetEditor);
    $("btn-target-cancel").addEventListener("click", leaveTargetEditor);
    $("btn-restore-back").addEventListener("click", () => switchView("dashboard"));
    $("btn-restore-cancel").addEventListener("click", () => switchView("dashboard"));

    $("btn-sync-primary").addEventListener("click", () => {
      if (state.isSyncing) {
        invoke("cancel_active_job").catch(showToast);
      } else {
        invoke("start_sync_all").catch(showToast);
      }
    });

    for (const id of ["btn-dash-add-folder", "btn-set-add-folder"]) {
      $(id).addEventListener("click", () => openFolderEditor(null));
    }
    for (const id of ["folders-container", "set-folders-list"]) {
      $(id).addEventListener("click", async (event) => {
        const button = event.target.closest("button[data-action]");
        if (!button) return;
        const action = button.dataset.action;
        if (action === "add") {
          openFolderEditor(null);
          return;
        }
        const folderId = button.closest("[data-folder-id]").dataset.folderId;
        const folder = state.config.folders.find((item) => item.id === folderId);
        if (!folder) return;
        if (action === "edit") openFolderEditor(folder);
        if (action === "open") invoke("open_local_folder", { path: folder.local_dir }).catch(showToast);
        if (action === "sync") invoke("sync_single_folder", { folderId }).catch(showToast);
        if (action === "delete" && await confirmDialog(`移除「${folder.name}」的同步配置？本地和云端文件都会保留。`, { title: "删除同步文件夹", kind: "warning" })) {
          state.config.folders = state.config.folders.filter((item) => item.id !== folderId);
          renderFolders();
          void persistConfigImmediate();
        }
      });
      $(id).addEventListener("change", (event) => {
        const input = event.target.closest("[data-action=toggle]");
        if (!input) return;
        const folderId = input.closest("[data-folder-id]").dataset.folderId;
        const folder = state.config.folders.find((item) => item.id === folderId);
        folder.enabled = input.checked;
        renderFolders();
        void persistConfigImmediate();
      });
    }
    for (const id of ["btn-folder-back", "btn-folder-cancel"]) {
      $(id).addEventListener("click", () => leaveFolderEditor().catch(showToast));
    }
    $("btn-fld-save").addEventListener("click", () => saveFolderEditor().catch(showToast));
    $("fld-local-dir").addEventListener("input", updateFolderPreview);
    $("fld-remote-subdir").addEventListener("input", updateFolderPreview);
    for (const id of ["fld-target-all", "fld-target-selected", "fld-target-list"]) {
      $(id).addEventListener("change", updateFolderPreview);
    }
    $("btn-fld-browse").addEventListener("click", async () => {
      try {
        const editor = state.folderEditor;
        const picked = await openDialog({ directory: true, multiple: false, title: "选择需要同步的本地文件夹" });
        if (state.folderEditor !== editor || typeof picked !== "string" || !picked) return;
        const previous = folderName($("fld-local-dir").value);
        const name = folderName(picked);
        const subdirInput = $("fld-remote-subdir");
        if (!subdirInput.value.trim() || subdirInput.value.trim() === cleanSubdir(previous)) subdirInput.value = cleanSubdir(name);
        $("fld-local-dir").value = picked;
        updateFolderPreview();
      } catch (err) {
        showToast(String(err));
      }
    });

    $("btn-skip-debounce").addEventListener("click", () => {
      invoke("skip_debounce").catch(showToast);
    });

    $("dash-bisync-toggle").addEventListener("change", (e) => {
      state.config.bisync_enabled = e.currentTarget.checked;
      if (state.config.bisync_enabled && !state.config.bisync_target_id && state.config.targets[0]) {
        state.config.bisync_target_id = state.config.targets[0].id;
      }
      persistConfigImmediate();
      renderBisyncBar();
      renderTargets();
    });
    $("dash-bisync-target").addEventListener("change", (e) => {
      state.config.bisync_target_id = e.currentTarget.value;
      persistConfigImmediate();
      renderTargets();
    });
    $("dash-bisync-auto").addEventListener("change", (e) => {
      state.config.bisync_auto = e.currentTarget.checked;
      persistConfigImmediate();
    });
    $("btn-run-bisync").addEventListener("click", () => {
      invoke("run_bisync_now").catch(showToast);
    });

    $("btn-dash-add-target").addEventListener("click", () => openTargetEditor(null));
    $("btn-set-add-target").addEventListener("click", () => openTargetEditor(null));

    async function handleImportConf(feedbackElId) {
      try {
        const picked = await openDialog({
          directory: false,
          multiple: false,
          title: "选择 rclone.conf 配置文件",
          filters: [{ name: "Rclone Config", extensions: ["conf", "ini", "txt"] }],
        });
        if (typeof picked !== "string" || !picked) return;
        const imported = await invoke("import_rclone_conf", { path: picked });
        state.config.targets.push(...imported);
        state.configRev++;
        await flushSave();
        renderAllMain();
        renderSettingsTargetsMiniList();
        if (feedbackElId) {
          $(feedbackElId).textContent = `已导入并保存 ${imported.length} 个存储目标`;
          $(feedbackElId).classList.remove("hidden");
        }
      } catch (err) {
        showToast(String(err));
      }
    }

    $("btn-dash-import").addEventListener("click", () => void handleImportConf(null));
    $("btn-set-import").addEventListener("click", () => void handleImportConf("set-import-msg"));

    $("btn-clear-history").addEventListener("click", async () => {
      try {
        state.history = await invoke("clear_sync_history");
        renderHistory();
      } catch (err) {
        showToast(String(err));
      }
    });

    // 设置项自动保存
    $("set-launch-sync").addEventListener("change", (e) => {
      state.config.auto_sync_on_launch = e.currentTarget.checked;
      persistConfigImmediate();
    });
    $("set-minimize-tray").addEventListener("change", (e) => {
      state.config.minimize_to_tray = e.currentTarget.checked;
      persistConfigImmediate();
    });
    $("set-autostart").addEventListener("change", async (e) => {
      const targetVal = e.currentTarget.checked;
      try {
        state.autostart = await invoke("set_autostart", { enabled: targetVal });
        e.currentTarget.checked = state.autostart;
      } catch (err) {
        e.currentTarget.checked = state.autostart;
        showToast(String(err));
      }
    });
    $("set-watch-enabled").addEventListener("change", (e) => {
      state.config.watch_enabled = e.currentTarget.checked;
      persistConfigImmediate();
    });
    function bindClampedInt(id, min, max, fallback, getter, setter) {
      const inp = $(id);
      inp.addEventListener("input", (e) => {
        const v = parseInt(e.currentTarget.value, 10);
        if (Number.isFinite(v)) {
          setter(Math.max(min, Math.min(max, v)));
          scheduleAutoSave();
        }
      });
      const commit = (e) => {
        const raw = parseInt(e.currentTarget.value, 10);
        const clamped = Number.isFinite(raw) ? Math.max(min, Math.min(max, raw)) : fallback;
        const domChanged = e.currentTarget.value !== String(clamped);
        const valChanged = getter() !== clamped;
        e.currentTarget.value = String(clamped);
        setter(clamped);
        if (domChanged || valChanged || state.saveTimer) {
          persistConfigImmediate();
        }
      };
      inp.addEventListener("change", commit);
      inp.addEventListener("blur", commit);
    }

    bindClampedInt("set-debounce", 3, 600, 20, () => state.config.debounce_seconds, (v) => (state.config.debounce_seconds = v));
    bindClampedInt("set-interval", 0, 10080, 0, () => state.config.sync_interval_minutes, (v) => (state.config.sync_interval_minutes = v));
    bindClampedInt("set-retention", 0, 3650, 30, () => state.config.archive_retention_days, (v) => (state.config.archive_retention_days = v));
    bindClampedInt("set-history-limit", 1, 2000, 50, () => state.config.max_history_records, (v) => (state.config.max_history_records = v));

    $("set-crypt-enabled").addEventListener("change", (e) => {
      state.config.crypt_enabled = e.currentTarget.checked;
      $("crypt-fields-wrap").classList.toggle("hidden", !state.config.crypt_enabled);
      persistConfigImmediate();
    });
    $("set-crypt-pass").addEventListener("input", (e) => {
      state.config.crypt_password = e.currentTarget.value;
      scheduleAutoSave();
    });
    $("set-crypt-salt").addEventListener("input", (e) => {
      state.config.crypt_salt = e.currentTarget.value;
      scheduleAutoSave();
    });
    $("btn-toggle-pass").addEventListener("click", () => {
      const inp = $("set-crypt-pass");
      inp.type = inp.type === "password" ? "text" : "password";
    });
    $("btn-toggle-salt").addEventListener("click", () => {
      const inp = $("set-crypt-salt");
      inp.type = inp.type === "password" ? "text" : "password";
    });
    $("btn-gen-pass").addEventListener("click", async () => {
      try {
        const secret = await invoke("generate_secret", { len: 24 });
        state.config.crypt_password = secret;
        $("set-crypt-pass").value = secret;
        persistConfigImmediate();
      } catch (err) {
        showToast(String(err));
      }
    });
    $("btn-gen-salt").addEventListener("click", async () => {
      try {
        const secret = await invoke("generate_secret", { len: 20 });
        state.config.crypt_salt = secret;
        $("set-crypt-salt").value = secret;
        persistConfigImmediate();
      } catch (err) {
        showToast(String(err));
      }
    });
    $("btn-copy-recovery").addEventListener("click", async () => {
      try {
        await flushSave();
        const guide = await invoke("get_recovery_guide");
        await navigator.clipboard.writeText(guide);
        const btn = $("btn-copy-recovery");
        btn.textContent = "已复制恢复指南";
        setTimeout(() => (btn.textContent = "复制恢复指南"), 2200);
      } catch (err) {
        showToast(`复制失败: ${err}`);
      }
    });

    $("set-low-memory").addEventListener("change", (e) => {
      state.config.webview_low_memory = e.currentTarget.checked;
      $("btn-rebuild-win").classList.toggle("hidden", state.config.webview_low_memory === state.initialLowMemory);
      persistConfigImmediate();
    });
    $("btn-rebuild-win").addEventListener("click", async () => {
      try {
        await flushSave();
        await invoke("rebuild_webview_window");
      } catch (err) {
        showToast(String(err));
      }
    });

    $("set-rclone-path").addEventListener("input", (e) => {
      state.config.rclone_path = e.currentTarget.value;
      state.providers = [];
      scheduleAutoSave();
    });
    $("btn-browse-rclone").addEventListener("click", async () => {
      try {
        const isWin = /Windows/i.test(navigator.userAgent);
        const picked = await openDialog({
          directory: false,
          multiple: false,
          title: "选择 rclone 可执行文件",
          ...(isWin ? { filters: [{ name: "Executable", extensions: ["exe"] }] } : {}),
        });
        if (typeof picked === "string" && picked) {
          state.config.rclone_path = picked;
          state.providers = [];
          $("set-rclone-path").value = picked;
          persistConfigImmediate();
        }
      } catch (err) {
        showToast(String(err));
      }
    });
    $("btn-clear-rclone").addEventListener("click", () => {
      state.config.rclone_path = "";
      state.providers = [];
      $("set-rclone-path").value = "";
      persistConfigImmediate();
    });

    $("set-theme").addEventListener("change", (e) => {
      state.config.theme = e.currentTarget.value;
      applyTheme(state.config.theme);
      persistConfigImmediate();
    });

    // 存储目标编辑事件
    $("tgt-name").addEventListener("input", (e) => {
      if (state.editor.draft) state.editor.draft.name = e.currentTarget.value;
    });
    $("tgt-remote-dir").addEventListener("input", (e) => {
      if (state.editor.draft) {
        state.editor.draft.remote_dir = e.currentTarget.value;
        const mirror = $("tgt-local-dest-mirror");
        if (mirror) mirror.value = e.currentTarget.value;
      }
    });
    document.querySelectorAll("#tgt-proto-tabs .proto-tab").forEach((btn) => {
      btn.addEventListener("click", (e) => {
        const tab = e.currentTarget.dataset.proto;
        const draft = state.editor.draft;
        state.editor.modeTab = tab;
        if (tab !== "__more__" && draft.protocol !== tab) {
          const prevProto = draft.protocol;
          draft.protocol = tab;
          draft.options = tab === "webdav" ? { vendor: "other" } : tab === "s3" ? { provider: "Other" } : {};
          if (tab === "local" && draft.remote_dir === "RcloneFlash") {
            draft.remote_dir = "";
            $("tgt-remote-dir").value = "";
          } else if (prevProto === "local" && tab !== "local" && !(draft.remote_dir || "").trim()) {
            draft.remote_dir = "RcloneFlash";
            $("tgt-remote-dir").value = "RcloneFlash";
          }
          state.editor.authSeq++;
          state.editor.testSeq++;
        }
        $("tgt-test-result").classList.add("hidden");
        $("target-form-error").classList.add("hidden");
        renderTargetEditorBody();
      });
    });

    $("tgt-provider-search").addEventListener("input", (e) => {
      state.editor.providerQuery = e.currentTarget.value;
      renderTargetEditorBody();
    });
    $("tgt-provider-select").addEventListener("change", (e) => {
      const chosen = e.currentTarget.value;
      const draft = state.editor.draft;
      if (!chosen || chosen === draft.protocol) return;
      const prevProto = draft.protocol;
      draft.protocol = chosen;
      draft.options = chosen === "webdav" ? { vendor: "other" } : chosen === "s3" ? { provider: "Other" } : {};
      if (chosen === "local" && draft.remote_dir === "RcloneFlash") {
        draft.remote_dir = "";
        $("tgt-remote-dir").value = "";
      } else if (prevProto === "local" && chosen !== "local" && !(draft.remote_dir || "").trim()) {
        draft.remote_dir = "RcloneFlash";
        $("tgt-remote-dir").value = "RcloneFlash";
      }
      state.editor.authSeq++;
      state.editor.testSeq++;
      $("tgt-test-result").classList.add("hidden");
      $("target-form-error").classList.add("hidden");
      renderTargetEditorBody();
    });
    $("btn-tgt-advanced").addEventListener("click", () => {
      state.editor.showAdvanced = !state.editor.showAdvanced;
      renderTargetOptionsSection();
    });
    $("btn-tgt-oauth").addEventListener("click", async () => {
      const draft = state.editor.draft;
      if (!draft) return;
      const seq = ++state.editor.authSeq;
      state.editor.authorizing = true;
      state.editor.authCanceled = false;
      renderTargetOptionsSection();
      try {
        const token = await invoke("authorize_provider", { protocol: draft.protocol });
        if (seq !== state.editor.authSeq || state.editor.draft !== draft) return;
        if (!draft.options) draft.options = {};
        draft.options.token = token;
        $("target-form-error").classList.add("hidden");
      } catch (err) {
        if (seq !== state.editor.authSeq || state.editor.authCanceled || String(err).includes("已取消")) return;
        $("target-form-error").textContent = String(err);
        $("target-form-error").classList.remove("hidden");
      } finally {
        if (seq === state.editor.authSeq) {
          state.editor.authorizing = false;
          renderTargetOptionsSection();
        }
      }
    });
    $("btn-tgt-oauth-cancel").addEventListener("click", () => {
      state.editor.authCanceled = true;
      state.editor.authSeq++;
      invoke("cancel_authorize").catch(() => {});
      state.editor.authorizing = false;
      renderTargetOptionsSection();
    });

    $("btn-tgt-test").addEventListener("click", async () => {
      const draft = state.editor.draft;
      if (!draft) return;
      const seq = ++state.editor.testSeq;
      const box = $("tgt-test-result");
      box.className = "alert alert-info";
      box.textContent = "正在连接并校验权限...";
      box.classList.remove("hidden");
      try {
        const res = await invoke("test_connection", { config: state.config, target: draft });
        if (seq !== state.editor.testSeq || state.editor.draft !== draft) return;
        box.className = `alert ${res.ok ? "alert-ok" : "alert-danger"}`;
        box.textContent = res.detail ? `${res.message}\n${res.detail}` : res.message;
      } catch (err) {
        if (seq !== state.editor.testSeq || state.editor.draft !== draft) return;
        box.className = "alert alert-danger";
        box.textContent = String(err);
      }
    });

    $("btn-tgt-save").addEventListener("click", () => {
      const draft = state.editor.draft;
      if (!draft.options) draft.options = {};
      draft.name = (draft.name || "").trim() || draft.protocol;
      draft.remote_dir = (draft.remote_dir || "").trim() || (draft.protocol === "local" ? "" : "RcloneFlash");
      const showFormErr = (msg) => {
        $("target-form-error").textContent = msg;
        $("target-form-error").classList.remove("hidden");
      };

      if (draft.protocol === "local" && !draft.remote_dir) {
        return showFormErr("请选择本地或移动硬盘的目标备份路径");
      }
      if (draft.protocol === "webdav" && !(draft.options.url || "").trim()) {
        return showFormErr("请填写 WebDAV 服务器地址");
      }
      if (
        draft.protocol === "s3" &&
        (!(draft.options.access_key_id || "").trim() || !(draft.options.secret_access_key || "").trim())
      ) {
        return showFormErr("请填写 S3 的 Access Key ID 和 Secret Access Key");
      }
      if (
        draft.protocol === "sftp" &&
        (!(draft.options.host || "").trim() || !(draft.options.user || "").trim())
      ) {
        return showFormErr("请填写 SFTP 服务器地址和 SSH 用户名");
      }
      if (draft.protocol !== "local" && (!QUICK_FIELDS[draft.protocol] || state.editor.modeTab === "__more__")) {
        const provider = state.providers.find((p) => p.Name === draft.protocol);
        const missing = (provider?.Options || []).find(
          (o) => o.Required && !o.DefaultStr && !(draft.options[o.Name] || "").trim()
        );
        if (missing) {
          return showFormErr(`请填写必填参数: ${missing.Name}`);
        }
      }

      delete state.targetTestCache[draft.id];
      const idx = state.config.targets.findIndex((t) => t.id === draft.id);
      if (idx >= 0) state.config.targets[idx] = draft;
      else state.config.targets.push(draft);

      persistConfigImmediate();
      renderAllMain();
      switchView(state.targetReturnView || "dashboard");
    });

    // 还原页事件
    $("restore-target-select").addEventListener("change", (e) => {
      void loadRestoreFiles(e.currentTarget.value);
    });
    $("restore-folder-select").addEventListener("change", (e) => {
      void loadRestoreFiles(state.restore.targetId, e.currentTarget.value);
    });
    $("restore-search").addEventListener("input", (e) => {
      state.restore.query = e.currentTarget.value;
      renderRestoreList();
    });
    $("btn-restore-refresh").addEventListener("click", () => {
      void loadRestoreFiles(state.restore.targetId);
    });
    $("btn-restore-start").addEventListener("click", async () => {
      if (!state.restore.targetId) return;
      const { targetId, remoteSubdir } = state.restore;
      try {
        const picked = await openDialog({
          directory: true,
          multiple: false,
          title: "选择还原下载目标文件夹（建议为空文件夹）",
        });
        if (typeof picked === "string" && picked) {
          await invoke("restore_cloud_to_dir", {
            targetId,
            remoteSubdir,
            targetDir: picked,
          });
          switchView("dashboard");
        }
      } catch (err) {
        showToast(String(err));
      }
    });
  }

  async function init() {
    bindStaticEvents();

    await listen("app-toast", (ev) => {
      showToast(String(ev.payload || ""));
    });
    await listen("sync-started", () => {
      state.isSyncing = true;
      renderStatusAndProgress();
      renderBisyncBar();
    });
    await listen("sync-progress", (ev) => {
      state.isSyncing = true;
      state.progress = ev.payload;
      renderStatusAndProgress();
    });
    await listen("sync-finished", (ev) => {
      const p = ev.payload;
      state.history = p.history || state.history;
      if (state.config && p.last_sync_epoch_secs) {
        state.config.last_sync_epoch_secs = p.last_sync_epoch_secs;
      }
      if (p.all_done) {
        state.isSyncing = false;
        state.progress = null;
      }
      renderStatusAndProgress();
      renderBisyncBar();
      renderHistory();
    });
    await listen("sync-idle", () => {
      state.isSyncing = false;
      state.progress = null;
      renderStatusAndProgress();
      renderBisyncBar();
    });
    await listen("watcher-state", (ev) => {
      state.watcherState = ev.payload;
      renderStatusAndProgress();
    });

    const data = await invoke("get_initial_state");
    state.config = data.config;
    state.history = data.history || [];
    state.dataDir = data.data_dir;
    state.isReady = data.is_ready;
    state.isSyncing = data.is_syncing;
    state.autostart = data.autostart;
    state.rcloneInfo = data.rclone_info;
    state.watcherState = data.watcher_state || state.watcherState;
    state.progress = data.progress || null;
    state.initialLowMemory = !!data.config.webview_low_memory;

    applyTheme(state.config.theme || "system");
    renderAllMain();
  }

  window.addEventListener("DOMContentLoaded", () => {
    init().catch((err) => showToast(`初始化失败: ${err}`));
  });
})();
