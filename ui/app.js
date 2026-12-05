(function () {
  "use strict";

  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;
  const { open: openDialog, save: saveDialog } = window.__TAURI__.dialog;

  // 应用内主题自适应确认弹窗，替代系统原生消息框以保持深浅色外观跨平台一致
  let activeConfirmResolve = null;
  function confirmDialog(message, opts = {}) {
    const backdrop = document.getElementById("confirm-modal");
    const titleEl = document.getElementById("confirm-modal-title");
    const msgEl = document.getElementById("confirm-modal-msg");
    const okBtn = document.getElementById("btn-confirm-ok");
    const cancelBtn = document.getElementById("btn-confirm-cancel");
    if (!backdrop || !titleEl || !msgEl || !okBtn || !cancelBtn) {
      return Promise.resolve(false);
    }
    if (activeConfirmResolve) {
      activeConfirmResolve(false);
      activeConfirmResolve = null;
    }

    const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    titleEl.textContent = opts.title || "确认操作";
    msgEl.textContent = message || "";
    okBtn.textContent = opts.okText || "确定";
    cancelBtn.textContent = opts.cancelText || "取消";
    okBtn.className = opts.danger ? "btn btn-danger btn-sm" : "btn btn-primary btn-sm";
    backdrop.classList.remove("hidden");

    return new Promise((resolve) => {
      const finish = (result) => {
        if (activeConfirmResolve !== finish) return;
        activeConfirmResolve = null;
        backdrop.classList.add("hidden");
        okBtn.removeEventListener("click", onOk);
        cancelBtn.removeEventListener("click", onCancel);
        backdrop.removeEventListener("click", onBackdrop);
        document.removeEventListener("keydown", onKeyDown, true);
        if (opener && opener.isConnected && typeof opener.focus === "function") {
          opener.focus();
        }
        resolve(result);
      };
      const onOk = () => finish(true);
      const onCancel = () => finish(false);
      const onBackdrop = (e) => {
        if (e.target === backdrop) finish(false);
      };
      const onKeyDown = (e) => {
        if (e.key === "Escape") {
          e.preventDefault();
          e.stopImmediatePropagation();
          finish(false);
          return;
        }
        if (e.key === "Tab") {
          e.preventDefault();
          const cur = document.activeElement;
          if (e.shiftKey) {
            (cur === cancelBtn || !backdrop.contains(cur) ? okBtn : cancelBtn).focus();
          } else {
            (cur === okBtn || !backdrop.contains(cur) ? cancelBtn : okBtn).focus();
          }
        }
      };

      activeConfirmResolve = finish;
      okBtn.addEventListener("click", onOk);
      cancelBtn.addEventListener("click", onCancel);
      backdrop.addEventListener("click", onBackdrop);
      document.addEventListener("keydown", onKeyDown, true);
      // 不可撤销操作默认聚焦取消按钮，降低误按回车风险
      (opts.danger ? cancelBtn : okBtn).focus();
    });
  }

  const AREA_LABEL = {
    storage: "独立仓库",
    sync: "同步目录",
    history: "回收站",
  };

  function targetBehaviorLabel(t) {
    const del = t.sync_deletions !== false;
    const hist = !!t.history_enabled;
    if (del && !hist) return "镜像同步";
    if (del && hist) return "同步 + 回收站";
    if (!del && !hist) return "仅上传不删";
    return "仅上传 + 旧版本";
  }

  function targetHistoryLimitTag(t) {
    if (!t.history_enabled) return "";
    const parts = [];
    if (t.history_retention_days > 0) parts.push(`${t.history_retention_days}天`);
    if (t.history_max_versions > 0) parts.push(`${t.history_max_versions}版`);
    return parts.length > 0 ? `保留 ${parts.join("·")}` : "历史不限";
  }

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
    // 云端文件管理
    files: {
      targetId: "",
      area: "sync",
      relPath: "",
      items: [],
      selectedNames: new Set(),
      loading: false,
      busyAction: "",
      busyNames: new Set(),
      query: "",
      seq: 0,
      cacheEpoch: 0,
      cache: new Map(),
      cachedAt: 0,
      fromCache: false,
    },
    // 配置包导出 / 导入状态
    pkgExport: {
      targetIds: new Set(),
      folderIds: new Set(),
      busy: false,
    },
    pkgImport: {
      filePath: "",
      preview: null,
      mode: "merge",
      importCrypt: false,
      cryptTouched: false,
      importPrefs: false,
      prefsTouched: false,
      importBisync: false,
      pauseEmpty: true,
      targetRows: [],
      folderRows: [],
      busy: false,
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

  const THEME_ICONS = {
    system: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="2.5" y="3.5" width="19" height="13" rx="2"></rect><path d="M8 20.5h8M12 16.5v4"></path></svg>',
    light: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="4"></circle><path d="M12 2.5v2M12 19.5v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2.5 12h2M19.5 12h2M4.93 19.07l1.41-1.41M17.66 6.34l1.41-1.41"></path></svg>',
    dark: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20.5 14.5A8.5 8.5 0 0 1 9.5 3.5a8.5 8.5 0 1 0 11 11z"></path></svg>',
  };

  function applyTheme(themePref) {
    const pref = themePref === "dark" || themePref === "light" ? themePref : "system";
    const sysDark = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches;
    const effective = pref === "dark" ? "dark" : pref === "light" ? "light" : sysDark ? "dark" : "light";
    document.documentElement.setAttribute("data-theme", effective);
    const btn = $("btn-theme");
    const labelMap = { system: "主题：跟随系统（点击切换）", light: "主题：浅色模式（点击切换）", dark: "主题：深色模式（点击切换）" };
    if (btn) {
      btn.innerHTML = THEME_ICONS[pref];
      btn.title = labelMap[pref];
      btn.setAttribute("aria-label", labelMap[pref]);
    }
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

    // 同步/传输进度（主页与云盘页同步更新）
    const box = $("progress-box");
    const fBox = $("files-progress-box");
    const prog = state.progress;
    if (state.isSyncing && prog) {
      const pct = Math.max(0, Math.min(100, Number(prog.percent) || 0));
      const titleText = `${prog.target_name} · ${prog.trigger}`;
      const pctText = `${pct.toFixed(0)}%`;
      const fillWidth = `${pct.toFixed(1)}%`;
      const isItemOp = prog.phase === "deleting" || prog.phase === "restoring";
      const fileText = prog.current_file || (isItemOp ? "正在处理云端文件..." : "正在对比文件差异...");
      const bytesText =
        prog.total_bytes > 0 ? `${formatBytes(prog.bytes)} / ${formatBytes(prog.total_bytes)}` : `${prog.transfers}/${prog.total_transfers} 文件`;
      const statsText = isItemOp
        ? `已处理 ${prog.transfers} / ${prog.total_transfers} 项`
        : `${bytesText} · ${formatBytes(prog.speed)}/s`;
      box.classList.remove("hidden");
      $("prog-title").textContent = titleText;
      $("prog-pct").textContent = pctText;
      $("prog-fill").style.width = fillWidth;
      $("prog-file").textContent = fileText;
      $("prog-stats").textContent = statsText;
      if (fBox) {
        fBox.classList.remove("hidden");
        $("files-prog-title").textContent = titleText;
        $("files-prog-pct").textContent = pctText;
        $("files-prog-fill").style.width = fillWidth;
        $("files-prog-file").textContent = fileText;
        $("files-prog-stats").textContent = statsText;
      }
    } else if (state.isSyncing) {
      const ba = state.files.busyAction;
      const initTitle =
        ba === "delete"
          ? "正在准备删除任务..."
          : ba === "restore"
            ? "正在准备还原任务..."
            : "正在初始化传输任务...";
      const initDesc = ba ? "正在连接云端并准备操作" : "正在连接并扫描差异";
      box.classList.remove("hidden");
      $("prog-title").textContent = initTitle;
      $("prog-pct").textContent = "...";
      $("prog-fill").style.width = "10%";
      $("prog-file").textContent = initDesc;
      $("prog-stats").textContent = "";
      if (fBox) {
        fBox.classList.remove("hidden");
        $("files-prog-title").textContent = initTitle;
        $("files-prog-pct").textContent = "...";
        $("files-prog-fill").style.width = "10%";
        $("files-prog-file").textContent = initDesc;
        $("files-prog-stats").textContent = "";
      }
    } else {
      box.classList.add("hidden");
      fBox?.classList.add("hidden");
    }

    // 文件入口与入门提示
    $("btn-open-files").disabled = !cfg.targets || cfg.targets.length === 0;
    $("onboarding-hint")?.classList.toggle("hidden", !!state.isReady || (cfg.targets && cfg.targets.length > 0));
    for (const button of $("folders-container").querySelectorAll("[data-action=sync]")) {
      button.disabled = state.isSyncing || !state.isReady || button.dataset.routed !== "true";
    }
    if (state.activeView === "files") {
      updateFilesActionButtons();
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
    $("folders-container").innerHTML = cfg.folders.map((folder) => {
      const scope = folder.target_ids.length
        ? cfg.targets.filter((target) => folder.target_ids.includes(target.id)).map((target) => target.name).join("、")
        : "全部已启用目标";
      const subdirs = Array.isArray(folder.include_subdirs) ? folder.include_subdirs : [];
      const subdirTag = subdirs.length
        ? `<span class="tag tag-accent" title="仅同步子目录：${esc(subdirs.join("、"))}">${esc(
            subdirs.length <= 2 ? `仅同步: ${subdirs.join("、")}` : `仅同步 ${subdirs.length} 个子目录`
          )}</span>`
        : "";
      const routed = folder.enabled && isAbsoluteFolder(folder.local_dir) && !!cleanSubdir(folder.remote_subdir) && cfg.targets.some((target) => folderMatches(folder, target));
      return `<div class="mini-row folder-row" data-folder-id="${esc(folder.id)}">
        <input type="checkbox" data-action="toggle" aria-label="启用 ${esc(folder.name)}" ${folder.enabled ? "checked" : ""} />
        <div class="folder-info">
          <div class="folder-heading">
            <strong>${esc(folder.name)}</strong>
            <span class="tag">云端: /${esc(folder.remote_subdir)}</span>
            ${subdirTag}
            <span class="tag">${esc(scope || "未匹配目标")}</span>
          </div>
          <div class="folder-path" title="${esc(folder.local_dir)}">${esc(folder.local_dir)}</div>
        </div>
        <div class="folder-actions">
          <button class="btn btn-secondary btn-xs" data-action="open" type="button">打开</button>
          <button class="btn btn-secondary btn-xs" data-action="sync" data-routed="${routed}" type="button" ${!routed || state.isSyncing || !state.isReady ? "disabled" : ""}>同步</button>
          <button class="btn btn-secondary btn-xs" data-action="edit" type="button">编辑</button>
          <button class="btn btn-ghost btn-xs" data-action="delete" type="button">删除</button>
        </div>
      </div>`;
    }).join("") || '<button class="btn btn-ghost btn-sm folder-empty" data-action="add" type="button">+ 添加第一个同步文件夹</button>';
  }

  function folderEditorTargetIds() {
    return $("fld-target-all").checked ? [] : Array.from($("fld-target-list").querySelectorAll("input:checked"), (input) => input.value);
  }

  function folderEditorIncludeSubdirs() {
    const editor = state.folderEditor;
    if (!editor || !$("fld-scope-subdirs").checked) return [];
    return Array.from(editor.selectedSubdirs).sort((a, b) => a.toLowerCase().localeCompare(b.toLowerCase()));
  }

  function renderFolderSubdirs() {
    const editor = state.folderEditor;
    const box = $("fld-subdir-box");
    const listEl = $("fld-subdir-list");
    const hintEl = $("fld-subdir-hint");
    if (!editor || !box || !listEl || !hintEl) return;
    const partial = $("fld-scope-subdirs").checked;
    box.classList.toggle("hidden", !partial);
    if (!partial) return;

    if (editor.subdirLoading) {
      hintEl.textContent = "正在读取一级子目录...";
      listEl.innerHTML = "";
      return;
    }
    if (editor.subdirLoadErr) {
      hintEl.textContent = editor.subdirLoadErr;
      listEl.innerHTML = "";
      return;
    }

    const scannedSet = new Set(editor.scannedSubdirs);
    const missingChecked = Array.from(editor.selectedSubdirs).filter((name) => !scannedSet.has(name));
    const allNames = [...editor.scannedSubdirs, ...missingChecked];
    const selectedCount = editor.selectedSubdirs.size;

    if (allNames.length === 0) {
      hintEl.textContent = "当前目录下没有子文件夹；请先创建子目录后点刷新，或切回「整个文件夹」";
      listEl.innerHTML = "";
      return;
    }

    hintEl.textContent = `已选 ${selectedCount} / ${allNames.length} 个子目录；未勾选的子目录和根目录散落文件将跳过`;
    listEl.innerHTML = allNames.map((name) => {
      const checked = editor.selectedSubdirs.has(name);
      const missingTag = scannedSet.has(name) ? "" : "（当前不存在）";
      return `<label class="switch-inline folder-subdir-item" title="${esc(name + missingTag)}">
        <input type="checkbox" class="fld-subdir-chk" value="${esc(name)}" ${checked ? "checked" : ""} />
        <span class="folder-subdir-name">${esc(name)}${missingTag}</span>
      </label>`;
    }).join("");
  }

  async function loadFolderSubdirs(force = false) {
    const editor = state.folderEditor;
    if (!editor || !$("fld-scope-subdirs").checked) return;
    const localDir = $("fld-local-dir").value.trim();
    if (!isAbsoluteFolder(localDir)) {
      editor.scannedSubdirs = [];
      editor.loadedLocalDir = "";
      editor.subdirLoading = false;
      editor.subdirLoadErr = "请先在上方选择或输入本地文件夹路径";
      renderFolderSubdirs();
      return;
    }
    if (!force && editor.loadedLocalDir === localDir && !editor.subdirLoadErr) {
      renderFolderSubdirs();
      return;
    }
    const seq = ++editor.subdirLoadSeq;
    editor.subdirLoading = true;
    editor.subdirLoadErr = "";
    renderFolderSubdirs();
    try {
      const names = await invoke("list_local_subdirs", { path: localDir });
      if (state.folderEditor !== editor || seq !== editor.subdirLoadSeq) return;
      editor.scannedSubdirs = Array.isArray(names) ? names : [];
      editor.loadedLocalDir = localDir;
      editor.subdirLoadErr = "";
    } catch (err) {
      if (state.folderEditor !== editor || seq !== editor.subdirLoadSeq) return;
      editor.scannedSubdirs = [];
      editor.loadedLocalDir = "";
      editor.subdirLoadErr = String(err);
    } finally {
      if (state.folderEditor === editor && seq === editor.subdirLoadSeq) {
        editor.subdirLoading = false;
        renderFolderSubdirs();
        updateFolderPreview();
      }
    }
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
    const partialSubdirs = folderEditorIncludeSubdirs();
    const partialMode = $("fld-scope-subdirs").checked;
    let srcLabel = localTail ? `本地 .../${localTail}/*` : "本地文件夹/*";
    let dstLabel = subdir ? `${base}/sync/${subdir}/*` : `${base}/sync/<云端文件夹名>/*`;
    if (partialMode) {
      const previewNames = partialSubdirs.length
        ? partialSubdirs.slice(0, 3).join("、") + (partialSubdirs.length > 3 ? ` 等 ${partialSubdirs.length} 个` : "")
        : "尚未勾选子目录";
      srcLabel = `仅同步子目录（${previewNames}）`;
      dstLabel = subdir ? `${base}/sync/${subdir}/` : `${base}/sync/<云端文件夹名>/`;
    }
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
    const initialSubdirs = Array.isArray(folder?.include_subdirs) ? folder.include_subdirs : [];
    state.folderEditor = {
      folder,
      returnView,
      selectedSubdirs: new Set(initialSubdirs),
      scannedSubdirs: [],
      subdirLoadSeq: 0,
      subdirLoadErr: "",
      subdirLoading: false,
      loadedLocalDir: "",
      subdirDebounce: null,
    };
    $("folder-error").textContent = "";
    $("folder-error").classList.add("hidden");
    $("btn-folder-back").textContent = "← 返回主页";
    $("folder-editor-title").textContent = folder ? "编辑文件夹" : "添加文件夹";
    $("fld-local-dir").value = folder?.local_dir || "";
    $("fld-name").value = folder?.name || "";
    $("fld-remote-subdir").value = folder?.remote_subdir || "";
    $("fld-scope-all").checked = initialSubdirs.length === 0;
    $("fld-scope-subdirs").checked = initialSubdirs.length > 0;
    const targetIds = folder?.target_ids || [];
    $("fld-target-all").checked = !targetIds.length;
    $("fld-target-selected").checked = !!targetIds.length;
    $("fld-target-list").innerHTML = state.config.targets.map((target) =>
      `<label class="switch-inline"><input type="checkbox" value="${esc(target.id)}" ${targetIds.includes(target.id) ? "checked" : ""} /> ${esc(target.name)}${target.enabled ? "" : "（已停用）"}</label>`
    ).join("") || '<div class="muted text-xs">还没有存储目标</div>';
    renderFolderSubdirs();
    updateFolderPreview();
    switchView("folder");
    if (initialSubdirs.length > 0) {
      void loadFolderSubdirs(true);
    }
  }

  async function leaveFolderEditor() {
    const editor = state.folderEditor;
    if (!editor || $("btn-fld-save").disabled) return;
    const { folder, returnView } = editor;
    const origSubdirs = (folder?.include_subdirs || []).slice().sort((a, b) => a.toLowerCase().localeCompare(b.toLowerCase()));
    const curSubdirs = folderEditorIncludeSubdirs();
    const changed = $("fld-local-dir").value !== (folder?.local_dir || "") ||
      $("fld-name").value !== (folder?.name || "") ||
      $("fld-remote-subdir").value !== (folder?.remote_subdir || "") ||
      $("fld-scope-subdirs").checked !== (origSubdirs.length > 0) ||
      curSubdirs.join("\0") !== origSubdirs.join("\0") ||
      $("fld-target-selected").checked !== !!folder?.target_ids.length ||
      folderEditorTargetIds().sort().join("\0") !== (folder?.target_ids || []).slice().sort().join("\0");
    if (changed && !await confirmDialog("放弃尚未保存的文件夹设置吗？", { title: "放弃更改", kind: "warning" })) return;
    if (editor.subdirDebounce) clearTimeout(editor.subdirDebounce);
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
    const includeSubdirs = folderEditorIncludeSubdirs();
    const error = $("folder-error");
    const invalid =
      !isAbsoluteFolder(localDir) ? "请输入本地文件夹的绝对路径。" :
      others.some((item) => localPathKey(item.local_dir) === localPathKey(localDir)) ? "该本地路径已添加。" :
      !rawSubdir ? "请填写云端文件夹名映射。" :
      !subdir || rawSubdir !== subdir ? "云端文件夹名只能是单层目录名，不能包含斜杠、连续点或非法字符。" :
      others.some((item) => item.remote_subdir.toLowerCase() === subdir.toLowerCase()) ? `云端文件夹名「${subdir}」已被其他配置使用，请手动修改为好区分的名称。` :
      $("fld-scope-subdirs").checked && !includeSubdirs.length ? "请至少勾选一个要同步的子目录。" :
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
      const saved = {
        id: folder?.id || "",
        name,
        local_dir: localDir,
        remote_subdir: subdir,
        enabled: folder?.enabled ?? true,
        target_ids: targetIds,
        include_subdirs: includeSubdirs,
      };
      const previous = state.config.folders;
      state.config.folders = folder ? previous.map((item) => item.id === folder.id ? saved : item) : [...previous, saved];
      if (!await persistConfigImmediate()) {
        state.config.folders = previous;
        error.textContent = "保存失败，请重试。当前填写内容已保留。";
        error.classList.remove("hidden");
        return;
      }
      if (state.folderEditor?.subdirDebounce) clearTimeout(state.folderEditor.subdirDebounce);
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
              <span class="tag">${esc(targetBehaviorLabel(t))}</span>
              ${targetHistoryLimitTag(t) ? `<span class="tag">${esc(targetHistoryLimitTag(t))}</span>` : ""}
              ${cfg.bisync_enabled && cfg.bisync_target_id === t.id ? '<span class="tag" style="color:var(--accent)">双向主盘</span>' : ""}
            </div>
            ${testHtml}
            <div class="target-actions">
              <div class="target-btns">
                <button class="btn btn-secondary btn-xs act-test" data-id="${esc(t.id)}" type="button">测试</button>
                <button class="btn btn-secondary btn-xs act-sync" data-id="${esc(t.id)}" type="button">同步</button>
                <button class="btn btn-secondary btn-xs act-files" data-id="${esc(t.id)}" type="button">文件</button>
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

    box.querySelectorAll(".act-files").forEach((el) => {
      el.addEventListener("click", (e) => openFilesView(e.currentTarget.dataset.id));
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
        invalidateFilesCache(id);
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

  function populateSettingsView() {
    const cfg = state.config;
    if (!cfg) return;
    $("settings-data-dir").textContent = `配置目录: ${state.dataDir}`;
    $("settings-error-box").classList.add("hidden");
    if (!state.keepPkgMsgOnce) {
      $("set-pkg-msg").classList.add("hidden");
    }
    state.keepPkgMsgOnce = false;

    $("set-launch-sync").checked = !!cfg.auto_sync_on_launch;
    $("set-minimize-tray").checked = !!cfg.minimize_to_tray;
    $("set-autostart").checked = !!state.autostart;
    $("set-watch-enabled").checked = !!cfg.watch_enabled;
    $("set-debounce").value = String(cfg.debounce_seconds ?? 20);
    $("set-interval").value = String(cfg.sync_interval_minutes ?? 0);
    $("set-history-limit").value = String(cfg.max_history_records ?? 50);

    $("set-crypt-enabled").checked = !!cfg.crypt_enabled;
    $("set-crypt-pass").value = cfg.crypt_password || "";
    $("set-crypt-salt").value = cfg.crypt_salt || "";
    $("crypt-fields-wrap").classList.toggle("hidden", !cfg.crypt_enabled);

    $("set-low-memory").checked = !!cfg.webview_low_memory;
    $("btn-rebuild-win").classList.toggle("hidden", cfg.webview_low_memory === state.initialLowMemory);
    $("set-rclone-path").value = cfg.rclone_path || "";

    renderRcloneProbeStatus();
  }

  function switchView(viewName) {
    if (state.activeView === "settings" && viewName !== "settings" && state.saveTimer) {
      void flushSave();
    }
    if (state.activeView === "export" && viewName !== "export") {
      clearExportSecrets();
    }
    if (state.activeView === "import" && viewName !== "import") {
      clearImportSessionUi();
    }
    state.activeView = viewName;

    const views = {
      dashboard: "view-dashboard",
      settings: "view-settings",
      target: "view-target",
      folder: "view-folder",
      files: "view-files",
      guide: "view-guide",
      export: "view-export",
      import: "view-import",
    };
    Object.entries(views).forEach(([key, elId]) => {
      $(elId).classList.toggle("hidden", key !== viewName);
    });

    const hideNav = viewName === "target" || viewName === "folder" || viewName === "export" || viewName === "import";
    $("topbar-nav").classList.toggle("hidden", hideNav);
    $("btn-nav-dashboard").classList.toggle("active", viewName === "dashboard");
    $("btn-open-files").classList.toggle("active", viewName === "files");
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
          sync_deletions: true,
          history_enabled: false,
          history_retention_days: 30,
          history_max_versions: 0,
          transfers: 2,
          checkers: 4,
          options: { vendor: "other" },
        };
    if (typeof draft.sync_deletions !== "boolean") draft.sync_deletions = true;
    if (typeof draft.history_enabled !== "boolean") draft.history_enabled = false;
    if (!Number.isFinite(Number(draft.history_retention_days))) draft.history_retention_days = 30;
    if (!Number.isFinite(Number(draft.history_max_versions))) draft.history_max_versions = 0;
    const trNum = Number(draft.transfers);
    draft.transfers = Number.isFinite(trNum) && trNum >= 1 ? Math.min(32, Math.trunc(trNum)) : 2;
    const ckNum = Number(draft.checkers);
    draft.checkers = Number.isFinite(ckNum) && ckNum >= 1 ? Math.min(64, Math.trunc(ckNum)) : 4;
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

    state.targetReturnView =
      state.activeView === "settings" ? "settings" : state.activeView === "files" ? "files" : "dashboard";
    $("btn-target-back").textContent =
      state.targetReturnView === "settings"
        ? "← 返回设置"
        : state.targetReturnView === "files"
          ? "← 返回云盘"
          : "← 返回主页";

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

    $("tgt-sync-deletions").checked = draft.sync_deletions !== false;
    $("tgt-history-enabled").checked = !!draft.history_enabled;
    $("tgt-history-max-versions").value = String(draft.history_max_versions ?? 0);
    $("tgt-history-retention-days").value = String(draft.history_retention_days ?? 30);
    $("tgt-history-limits").classList.toggle("hidden", !draft.history_enabled);
    $("tgt-transfers").value = String(draft.transfers || 2);
    $("tgt-checkers").value = String(draft.checkers || 4);
  }

  function renderFilesRecyclePill() {
    const pill = $("btn-files-recycle-pill");
    if (!pill) return;
    const target = (state.config?.targets || []).find((t) => t.id === state.files.targetId);
    if (!target) {
      pill.classList.add("hidden");
      return;
    }
    pill.classList.remove("hidden");
    if (target.history_enabled) {
      const limit = targetHistoryLimitTag(target);
      pill.className = "recycle-pill ok";
      pill.textContent = limit ? `回收站：已开启（${limit}）` : "回收站：已开启";
    } else {
      pill.className = "recycle-pill warn";
      pill.textContent = "回收站：未开启（删除将永久移除 · 点此开启）";
    }
  }

  // 云端文件管理（独立仓库 / 同步目录 / 回收站）
  const ICON_FOLDER_SVG = `<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"></path></svg>`;
  const ICON_FILE_SVG = `<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"></path><polyline points="14 2 14 8 20 8"></polyline></svg>`;

  function formatModTime(raw) {
    if (!raw) return "";
    const s = String(raw);
    return s.length >= 16 ? s.replace("T", " ").slice(0, 16) : s;
  }

  function showFilesNotice(msg, tone) {
    const errEl = $("files-error");
    const okEl = $("files-notice");
    if (!msg) {
      errEl.classList.add("hidden");
      okEl.classList.add("hidden");
      return;
    }
    const mode = tone === true || tone === "error" ? "error" : tone === "info" ? "info" : "ok";
    if (mode === "error") {
      errEl.textContent = msg;
      errEl.classList.remove("hidden");
      okEl.classList.add("hidden");
    } else {
      okEl.textContent = msg;
      okEl.className = mode === "info" ? "alert alert-info" : "alert alert-ok";
      okEl.classList.remove("hidden");
      errEl.classList.add("hidden");
    }
  }

  function renderFilesDownloadDestBar() {
    const dlDir = (state.config && state.config.download_dir) || "";
    const textEl = $("files-dl-dir-text");
    if (dlDir) {
      textEl.textContent = dlDir;
      textEl.title = dlDir;
    } else {
      textEl.textContent = "每次下载时选择";
      textEl.title = "";
    }
    $("btn-files-clear-dl-dir").classList.toggle("hidden", !dlDir);
    $("btn-files-open-dl-dir").classList.toggle("hidden", !dlDir);
    $("btn-files-download-as").classList.toggle("hidden", !dlDir);
  }

  function getSelectedCloudItems() {
    const f = state.files;
    return f.items
      .filter((item) => f.selectedNames.has(item.name))
      .map((item) => ({ name: item.name, is_dir: !!item.is_dir }));
  }

  const HISTORY_STAMP_RE = /^\d{4}-\d{2}-\d{2}_\d{6}$/;

  function formatTargetRootPath(target, area, trailingSlash) {
    const areaSeg = area === "storage" ? "storage" : area === "history" ? "history" : "sync";
    const rawDir = String(target?.remote_dir || "").replace(/\\/g, "/").trim();
    const isLocal = target?.protocol === "local";
    let base;
    if (isLocal) {
      const cleaned = rawDir.replace(/\/+$/, "");
      base = cleaned ? `${cleaned}/${areaSeg}` : `/${areaSeg}`;
    } else {
      const cleaned = rawDir.replace(/^\/+|\/+$/g, "");
      base = cleaned ? `/${cleaned}/${areaSeg}` : `/${areaSeg}`;
    }
    return trailingSlash ? `${base}/` : base;
  }

  function getHistoryRestoreContext() {
    const f = state.files;
    if (f.area !== "history" || !f.relPath) return null;
    const segs = f.relPath.split("/").filter(Boolean);
    const target = (state.config?.targets || []).find((t) => t.id === f.targetId);
    if (segs.length >= 2 && segs[0] === "storage" && HISTORY_STAMP_RE.test(segs[1])) {
      const rest = segs.slice(2).join("/");
      const rootDisp = formatTargetRootPath(target, "storage", false);
      return {
        destArea: "storage",
        destParentRel: rest,
        displayPrefix: rest ? `${rootDisp}/${rest}` : rootDisp,
      };
    }
    if (segs.length >= 3 && segs[0] === "sync" && HISTORY_STAMP_RE.test(segs[2])) {
      const subdir = segs[1];
      const rest = segs.slice(3).join("/");
      const destParentRel = rest ? `${subdir}/${rest}` : subdir;
      const rootDisp = formatTargetRootPath(target, "sync", false);
      return {
        destArea: "sync",
        destParentRel,
        displayPrefix: `${rootDisp}/${destParentRel}`,
      };
    }
    return null;
  }

  function updateFilesActionButtons() {
    const f = state.files;
    const isStorage = f.area === "storage";
    const isHistory = f.area === "history";
    const restoreCtx = getHistoryRestoreContext();
    const selCount = f.selectedNames.size;
    const mutating = !!f.busyAction;
    const busy = state.isSyncing || f.loading || mutating;

    $("files-storage-actions").classList.toggle("hidden", !isStorage);
    $("files-history-actions").classList.toggle("hidden", !isHistory);
    if (!isStorage) {
      $("files-mkdir-bar").classList.add("hidden");
    }

    $("files-target-select").disabled = mutating;
    $("btn-files-refresh").disabled = f.loading || mutating;
    $("btn-files-up").disabled = f.loading || mutating;
    $("btn-files-recycle-pill").disabled = mutating;
    document.querySelectorAll("#files-area-tabs [data-area]").forEach((btn) => {
      btn.disabled = mutating;
    });

    $("btn-files-mkdir").disabled = busy;
    $("btn-files-upload-file").disabled = busy;
    $("btn-files-upload-dir").disabled = busy;
    $("btn-files-delete").disabled = busy || selCount === 0;
    $("btn-files-delete").textContent =
      f.busyAction === "delete"
        ? "正在删除..."
        : selCount > 0
          ? `删除已选 (${selCount})`
          : "删除已选";

    const restoreBtn = $("btn-files-restore");
    if (restoreBtn) {
      restoreBtn.classList.toggle("hidden", !restoreCtx);
      restoreBtn.disabled = busy || !restoreCtx || selCount === 0;
      restoreBtn.textContent =
        f.busyAction === "restore"
          ? "正在还原..."
          : selCount > 0
            ? `还原已选到网盘 (${selCount})`
            : "还原已选到网盘";
    }

    const histDelBtn = $("btn-files-history-delete");
    if (histDelBtn) {
      histDelBtn.disabled = busy || !isHistory || selCount === 0;
      histDelBtn.textContent =
        f.busyAction === "delete"
          ? "正在删除..."
          : selCount > 0
            ? `彻底删除已选 (${selCount})`
            : "彻底删除已选";
    }

    const dlBtn = $("btn-files-download");
    const dlAsBtn = $("btn-files-download-as");
    dlBtn.textContent = selCount > 0 ? `下载已选（${selCount} 项）` : "下载当前目录全部";
    dlBtn.disabled = busy || !f.targetId || (f.items.length === 0 && !f.relPath);
    dlAsBtn.disabled = dlBtn.disabled;
  }

  function renderFilesBreadcrumb() {
    const f = state.files;
    const target = (state.config?.targets || []).find((t) => t.id === f.targetId);
    const segments = f.relPath ? f.relPath.split("/").filter(Boolean) : [];
    $("btn-files-up").classList.toggle("hidden", segments.length === 0);

    const rootLabel = formatTargetRootPath(target, f.area, segments.length === 0);
    const crumbs = [{ label: rootLabel, path: "" }];
    let acc = "";
    for (const seg of segments) {
      acc = acc ? `${acc}/${seg}` : seg;
      crumbs.push({ label: seg, path: acc });
    }

    const box = $("files-breadcrumb");
    box.innerHTML = crumbs
      .map((c, idx) => {
        const isLast = idx === crumbs.length - 1;
        const sep = idx > 0 ? `<span class="files-crumb-sep">/</span>` : "";
        return `${sep}<button type="button" class="files-crumb-btn ${isLast ? "current" : ""}" data-path="${esc(c.path)}" ${isLast || f.busyAction ? "disabled" : ""}>${esc(c.label)}</button>`;
      })
      .join("");

    box.querySelectorAll(".files-crumb-btn:not(.current)").forEach((btn) => {
      btn.addEventListener("click", (e) => {
        if (state.files.busyAction) return;
        state.files.relPath = e.currentTarget.dataset.path || "";
        void loadFilesDir();
      });
    });
  }

  function renderFilesList() {
    const f = state.files;
    const box = $("files-list");
    const stats = $("files-stats");
    const selAll = $("files-select-all");
    const isStorage = f.area === "storage";
    const restoreCtx = getHistoryRestoreContext();

    document.querySelectorAll("#files-area-tabs [data-area]").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.area === f.area);
    });
    renderFilesBreadcrumb();
    renderFilesDownloadDestBar();
    renderFilesRecyclePill();

    if (f.loading) {
      stats.textContent = "正在解密读取当前目录...";
      selAll.checked = false;
      selAll.disabled = true;
      box.innerHTML = `<div class="muted" style="padding:24px;text-align:center">正在加载...</div>`;
      updateFilesActionButtons();
      return;
    }

    const q = f.query.trim().toLowerCase();
    const filtered = q ? f.items.filter((item) => item.name.toLowerCase().includes(q)) : f.items;
    const dirCount = f.items.filter((i) => i.is_dir).length;
    const fileCount = f.items.length - dirCount;
    const totalBytes = f.items.reduce((sum, i) => sum + (i.is_dir ? 0 : Math.max(0, i.size)), 0);
    const cacheHint = f.cachedAt
      ? f.fromCache
        ? ` · 缓存于 ${formatClockTime(f.cachedAt)}（点刷新拉最新）`
        : ` · 已更新 ${formatClockTime(f.cachedAt)}`
      : "";
    stats.textContent = `${dirCount} 个文件夹 · ${fileCount} 个文件 · 当前层 ${formatBytes(totalBytes)}${q ? `（匹配 ${filtered.length} 项）` : ""}${cacheHint}`;

    const mutating = !!f.busyAction;
    const rowBusy = state.isSyncing || mutating;
    selAll.disabled = filtered.length === 0 || rowBusy;
    selAll.checked = filtered.length > 0 && filtered.every((i) => f.selectedNames.has(i.name));

    if (filtered.length === 0) {
      const emptyTip = q
        ? "没有匹配的文件或文件夹"
        : isStorage
          ? "独立仓库当前目录为空，可点击上方「上传文件 / 上传文件夹」或直接拖拽文件到此窗口"
          : f.area === "history"
            ? "当前回收站目录为空"
            : "当前同步目录为空（请先在主页执行一次同步）";
      box.innerHTML = `<div class="muted" style="padding:26px 16px;text-align:center">${esc(emptyTip)}</div>`;
      updateFilesActionButtons();
      return;
    }

    box.innerHTML = filtered
      .map((item) => {
        const checked = f.selectedNames.has(item.name);
        const isBusyRow = mutating && f.busyNames.has(item.name);
        const sizeText = item.is_dir ? "文件夹" : formatBytes(item.size);
        const timeText = formatModTime(item.mod_time);
        const metaText = timeText ? `${sizeText} · ${timeText}` : sizeText;
        const nameHtml = item.is_dir
          ? `<button type="button" class="file-name-btn act-file-open" data-name="${esc(item.name)}" ${mutating ? "disabled" : ""}>${esc(item.name)}</button>`
          : `<span class="file-name-text">${esc(item.name)}</span>`;
        const histRootHint =
          f.area === "history" && !f.relPath && item.is_dir
            ? item.name === "sync"
              ? '<span class="tag">同步目录</span>'
              : item.name === "storage"
                ? '<span class="tag">独立仓库</span>'
                : ""
            : "";
        const restoreBtn = restoreCtx
          ? `<button type="button" class="btn btn-secondary btn-xs act-file-restore" data-name="${esc(item.name)}" data-dir="${item.is_dir ? "1" : "0"}" ${rowBusy ? "disabled" : ""}>${isBusyRow && f.busyAction === "restore" ? "还原中..." : "还原"}</button>`
          : "";
        const delBtn = isStorage
          ? `<button type="button" class="btn btn-danger-ghost btn-xs act-file-del" data-name="${esc(item.name)}" data-dir="${item.is_dir ? "1" : "0"}" ${rowBusy ? "disabled" : ""}>${isBusyRow && f.busyAction === "delete" ? "删除中..." : "删除"}</button>`
          : f.area === "history"
            ? `<button type="button" class="btn btn-danger-ghost btn-xs act-file-hist-del" data-name="${esc(item.name)}" data-dir="${item.is_dir ? "1" : "0"}" ${rowBusy ? "disabled" : ""}>${isBusyRow && f.busyAction === "delete" ? "删除中..." : "彻底删除"}</button>`
            : "";
        return `
          <div class="file-row ${isBusyRow ? "deleting" : ""}">
            <div class="file-row-left">
              <input type="checkbox" class="file-row-chk" data-name="${esc(item.name)}" ${checked ? "checked" : ""} ${rowBusy ? "disabled" : ""} />
              <span class="file-icon ${item.is_dir ? "dir" : ""}">${item.is_dir ? ICON_FOLDER_SVG : ICON_FILE_SVG}</span>
              ${nameHtml}
              ${histRootHint}
            </div>
            <div class="file-row-right">
              <span class="file-meta">${esc(metaText)}</span>
              <div class="file-row-actions">
                ${restoreBtn}
                <button type="button" class="btn btn-secondary btn-xs act-file-dl" data-name="${esc(item.name)}" data-dir="${item.is_dir ? "1" : "0"}" ${rowBusy ? "disabled" : ""}>下载</button>
                ${delBtn}
              </div>
            </div>
          </div>
        `;
      })
      .join("");

    box.querySelectorAll(".file-row-chk").forEach((el) => {
      el.addEventListener("change", (e) => {
        const name = e.currentTarget.dataset.name;
        if (e.currentTarget.checked) f.selectedNames.add(name);
        else f.selectedNames.delete(name);
        selAll.checked = filtered.length > 0 && filtered.every((i) => f.selectedNames.has(i.name));
        updateFilesActionButtons();
      });
    });

    box.querySelectorAll(".act-file-open").forEach((el) => {
      el.addEventListener("click", (e) => {
        const name = e.currentTarget.dataset.name;
        f.relPath = f.relPath ? `${f.relPath}/${name}` : name;
        $("files-search").value = "";
        f.query = "";
        void loadFilesDir();
      });
    });

    box.querySelectorAll(".act-file-dl").forEach((el) => {
      el.addEventListener("click", (e) => {
        const name = e.currentTarget.dataset.name;
        const isDir = e.currentTarget.dataset.dir === "1";
        void triggerFilesDownload([{ name, is_dir: isDir }], false);
      });
    });

    box.querySelectorAll(".act-file-restore").forEach((el) => {
      el.addEventListener("click", (e) => {
        const name = e.currentTarget.dataset.name;
        const isDir = e.currentTarget.dataset.dir === "1";
        void triggerHistoryRestore([{ name, is_dir: isDir }]);
      });
    });

    box.querySelectorAll(".act-file-del").forEach((el) => {
      el.addEventListener("click", (e) => {
        const name = e.currentTarget.dataset.name;
        const isDir = e.currentTarget.dataset.dir === "1";
        void triggerStorageDelete([{ name, is_dir: isDir }]);
      });
    });

    box.querySelectorAll(".act-file-hist-del").forEach((el) => {
      el.addEventListener("click", (e) => {
        const name = e.currentTarget.dataset.name;
        const isDir = e.currentTarget.dataset.dir === "1";
        void triggerHistoryDelete([{ name, is_dir: isDir }]);
      });
    });

    updateFilesActionButtons();
  }

  // 云端文件浏览纯内存缓存（3 分钟有效，关闭窗口自动清空，避免重复消耗 WebDAV 请求配额）
  const FILES_CACHE_TTL_MS = 3 * 60 * 1000;
  const FILES_CACHE_MAX_ENTRIES = 120;

  function filesCacheKey(targetId, area, relPath) {
    return `${targetId}\0${area}\0${relPath || ""}`;
  }

  function formatClockTime(tsMs) {
    const d = new Date(tsMs);
    if (Number.isNaN(d.getTime())) return "";
    const hh = String(d.getHours()).padStart(2, "0");
    const mm = String(d.getMinutes()).padStart(2, "0");
    return `${hh}:${mm}`;
  }

  function invalidateFilesCache(targetId, area) {
    // 无论当前缓存是否为空都推进版本号，拦截写入前仍在途的旧 browse 响应回填缓存
    state.files.cacheEpoch++;
    const cache = state.files.cache;
    if (!cache || cache.size === 0) return;
    if (!targetId) {
      cache.clear();
      return;
    }
    const prefix = area ? `${targetId}\0${area}\0` : `${targetId}\0`;
    for (const key of Array.from(cache.keys())) {
      if (key.startsWith(prefix)) cache.delete(key);
    }
  }

  function invalidateFilesCacheByTargetName(targetName, areas) {
    const targets = (state.config && state.config.targets) || [];
    const raw = (targetName || "").trim();
    const tail = raw.includes(" → ") ? raw.split(" → ").pop().trim() : raw;
    const matched = raw ? targets.filter((t) => t.name === raw || t.name === tail) : [];
    if (matched.length === 0) {
      if (!areas) invalidateFilesCache();
      else {
        for (const t of targets) {
          for (const a of areas) invalidateFilesCache(t.id, a);
        }
      }
      return;
    }
    for (const t of matched) {
      if (!areas) invalidateFilesCache(t.id);
      else {
        for (const a of areas) invalidateFilesCache(t.id, a);
      }
    }
  }

  async function loadFilesDir(forceRefresh = false) {
    const f = state.files;
    if (!f.targetId) return;
    const key = filesCacheKey(f.targetId, f.area, f.relPath);
    const now = Date.now();

    if (!forceRefresh) {
      const hit = f.cache.get(key);
      if (hit && now - hit.fetchedAt < FILES_CACHE_TTL_MS) {
        // 命中内存缓存：递增值防旧请求回写覆盖，零网络请求秒开
        f.seq++;
        f.loading = false;
        f.items = hit.items;
        f.selectedNames = new Set();
        f.cachedAt = hit.fetchedAt;
        f.fromCache = true;
        $("files-error").classList.add("hidden");
        renderFilesList();
        return;
      }
    }

    const seq = ++f.seq;
    const reqEpoch = f.cacheEpoch;
    f.loading = true;
    f.items = [];
    f.selectedNames = new Set();
    f.cachedAt = 0;
    f.fromCache = false;
    $("files-error").classList.add("hidden");
    renderFilesList();

    try {
      const items = await invoke("browse_cloud_files", {
        targetId: f.targetId,
        area: f.area,
        relPath: f.relPath,
      });
      if (seq !== f.seq) return;
      if (reqEpoch !== f.cacheEpoch) {
        // 请求期间发生了写操作、同步完成或配置变更，丢弃旧响应并拉取最新目录
        void loadFilesDir(true);
        return;
      }
      const fetchedAt = Date.now();
      const list = items || [];
      f.items = list;
      f.cachedAt = fetchedAt;
      f.fromCache = false;
      f.cache.delete(key);
      f.cache.set(key, { items: list, fetchedAt });
      if (f.cache.size > FILES_CACHE_MAX_ENTRIES) {
        const oldestKey = f.cache.keys().next().value;
        if (oldestKey !== undefined) f.cache.delete(oldestKey);
      }
    } catch (err) {
      if (seq !== f.seq) return;
      if (reqEpoch !== f.cacheEpoch) {
        void loadFilesDir(true);
        return;
      }
      showFilesNotice(String(err), true);
    } finally {
      if (seq === f.seq) {
        f.loading = false;
        renderFilesList();
      }
    }
  }

  function openFilesView(initialTargetId, preferredArea) {
    const targets = (state.config && state.config.targets) || [];
    if (targets.length === 0) {
      showToast("请先至少添加一个存储目标");
      return;
    }
    const sel = $("files-target-select");
    sel.innerHTML = targets.map((t) => `<option value="${esc(t.id)}">${esc(t.name)} (${esc(t.protocol)})</option>`).join("");
    const chosenId =
      initialTargetId && targets.some((t) => t.id === initialTargetId) ? initialTargetId : targets[0].id;
    sel.value = chosenId;

    const hasSyncFolders = (state.config.folders || []).length > 0;
    state.files.targetId = chosenId;
    state.files.area = preferredArea || (hasSyncFolders ? "sync" : "storage");
    state.files.relPath = "";
    state.files.query = "";
    state.files.selectedNames = new Set();
    $("files-search").value = "";
    $("files-mkdir-bar").classList.add("hidden");
    showFilesNotice("", false);

    switchView("files");
    renderStatusAndProgress();
    void loadFilesDir();
  }

  async function triggerFilesDownload(itemsToDownload, forceAskDir) {
    const f = state.files;
    if (!f.targetId || state.isSyncing) return;
    let targetDir = !forceAskDir ? (state.config.download_dir || "").trim() : "";
    if (!targetDir) {
      try {
        const picked = await openDialog({
          directory: true,
          multiple: false,
          title: itemsToDownload.length > 0 ? "选择下载保存目录" : "选择当前目录的下载保存位置",
        });
        if (typeof picked !== "string" || !picked) return;
        targetDir = picked;
      } catch (err) {
        showFilesNotice(String(err), true);
        return;
      }
    }
    showFilesNotice("", false);
    try {
      await invoke("download_cloud_files", {
        targetId: f.targetId,
        area: f.area,
        baseRelPath: f.relPath,
        selectedItems: itemsToDownload,
        targetDir,
      });
    } catch (err) {
      showFilesNotice(String(err), true);
    }
  }

  async function triggerStorageUpload(localPaths) {
    const f = state.files;
    if (!f.targetId || state.isSyncing) return;
    if (f.area !== "storage") {
      showFilesNotice("请先切换到「独立仓库」标签页，再上传文件或文件夹。", true);
      return;
    }
    const cleanPaths = (localPaths || []).filter((p) => typeof p === "string" && p.trim());
    if (cleanPaths.length === 0) return;
    showFilesNotice("", false);
    try {
      await invoke("upload_storage_files", {
        targetId: f.targetId,
        destRelPath: f.relPath,
        localPaths: cleanPaths,
      });
    } catch (err) {
      showFilesNotice(String(err), true);
    }
  }

  async function submitCreateStorageFolder() {
    const f = state.files;
    if (f.area !== "storage" || !f.targetId) return;
    const raw = $("files-mkdir-input").value.trim();
    if (!raw) {
      showFilesNotice("请输入要创建的文件夹名称", true);
      return;
    }
    const btn = $("btn-files-mkdir-confirm");
    btn.disabled = true;
    try {
      await invoke("create_storage_folder", {
        targetId: f.targetId,
        parentRelPath: f.relPath,
        folderName: raw,
      });
      $("files-mkdir-input").value = "";
      $("files-mkdir-bar").classList.add("hidden");
      showFilesNotice(`已创建文件夹「${raw}」`, false);
      invalidateFilesCache(f.targetId, "storage");
      void loadFilesDir(true);
    } catch (err) {
      showFilesNotice(String(err), true);
    } finally {
      btn.disabled = false;
    }
  }

  async function triggerStorageDelete(itemsToDelete) {
    const f = state.files;
    if (f.area !== "storage" || !f.targetId || !itemsToDelete.length || state.isSyncing || f.busyAction) return;
    const curTargetId = f.targetId;
    const curRelPath = f.relPath;
    const prevFetchedAt = f.cachedAt;
    const startSeq = f.seq;
    const target = (state.config.targets || []).find((t) => t.id === curTargetId);
    const toRecycle = !!target?.history_enabled;
    const previewNames = itemsToDelete.slice(0, 3).map((i) => i.name).join("、");
    const more = itemsToDelete.length > 3 ? ` 等共 ${itemsToDelete.length} 项` : "";
    const msg = toRecycle
      ? `将「${previewNames}」${more}从独立仓库移入「回收站」吗？`
      : `当前目标未启用回收站，确认永久删除「${previewNames}」${more}吗？此操作无法撤销。`;
    const ok = await confirmDialog(msg, {
      title: toRecycle ? "移入回收站" : "永久删除确认",
      okText: toRecycle ? "移入回收站" : "永久删除",
      danger: !toRecycle,
    });
    if (!ok) return;

    const removedSet = new Set(itemsToDelete.map((i) => i.name));
    f.busyAction = "delete";
    f.busyNames = removedSet;
    showFilesNotice("", false);
    renderFilesList();

    let deletedCount = null;
    let deleteErr = null;
    try {
      deletedCount = await invoke("delete_storage_entries", {
        targetId: curTargetId,
        baseRelPath: curRelPath,
        items: itemsToDelete,
      });
    } catch (err) {
      deleteErr = String(err);
    } finally {
      f.busyAction = "";
      f.busyNames = new Set();
    }

    invalidateFilesCache(curTargetId, "storage");
    invalidateFilesCache(curTargetId, "history");

    if (deleteErr) {
      await loadFilesDir(true);
      showFilesNotice(deleteErr, "error");
      return;
    }

    // 服务端已确认删除：仅在期间未发生重载时原地移除并回填缓存，防止将加载中清空的空列表写入缓存。
    if (!f.loading && f.seq === startSeq && f.targetId === curTargetId && f.area === "storage" && f.relPath === curRelPath) {
      f.items = f.items.filter((i) => !removedSet.has(i.name));
      for (const n of removedSet) f.selectedNames.delete(n);
      const keptAt = prevFetchedAt || Date.now();
      f.cachedAt = keptAt;
      f.cache.set(filesCacheKey(curTargetId, "storage", curRelPath), { items: f.items, fetchedAt: keptAt });
      renderFilesList();
    }
    showFilesNotice(
      toRecycle ? `已将 ${deletedCount} 项移入「回收站」` : `已从独立仓库永久删除 ${deletedCount} 项`,
      "ok"
    );
  }

  async function triggerHistoryRestore(itemsToRestore) {
    const f = state.files;
    const restoreCtx = getHistoryRestoreContext();
    if (!restoreCtx || !f.targetId || !itemsToRestore.length || state.isSyncing || f.busyAction) return;
    const curTargetId = f.targetId;
    const curRelPath = f.relPath;
    const prevFetchedAt = f.cachedAt;
    const startSeq = f.seq;
    const target = (state.config.targets || []).find((t) => t.id === curTargetId);
    const previewNames = itemsToRestore.slice(0, 3).map((i) => i.name).join("、");
    const more = itemsToRestore.length > 3 ? ` 等共 ${itemsToRestore.length} 项` : "";
    const targetHint =
      itemsToRestore.length === 1
        ? `${restoreCtx.displayPrefix}/${itemsToRestore[0].name}`
        : `${restoreCtx.displayPrefix}/`;
    let msg = `确认将「${previewNames}」${more}原位还原到网盘吗？\n还原位置：${targetHint}`;
    if (target?.history_enabled) {
      msg += "\n（若目标位置已有同名新版，现役新版会先自动备份进回收站，不会丢失）";
    }
    if (restoreCtx.destArea === "sync" && target?.sync_deletions !== false) {
      msg += "\n\n提示：当前网盘开启了「本地删除同步删云端」，若本机目录缺少该文件，下次同步可能会再次移除；如果只需找回本机文件，建议直接点「下载」。";
    }

    const ok = await confirmDialog(msg, {
      title: "还原到网盘",
      okText: "确认还原",
      danger: false,
    });
    if (!ok) return;

    const restoredSet = new Set(itemsToRestore.map((i) => i.name));
    f.busyAction = "restore";
    f.busyNames = restoredSet;
    showFilesNotice("", false);
    renderFilesList();

    let restoredCount = null;
    let restoreErr = null;
    try {
      restoredCount = await invoke("restore_history_entries", {
        targetId: curTargetId,
        baseRelPath: curRelPath,
        items: itemsToRestore,
      });
    } catch (err) {
      restoreErr = String(err);
    } finally {
      f.busyAction = "";
      f.busyNames = new Set();
    }

    invalidateFilesCache(curTargetId, restoreCtx.destArea);
    invalidateFilesCache(curTargetId, "history");

    if (restoreErr) {
      await loadFilesDir(true);
      showFilesNotice(restoreErr, "error");
      return;
    }

    // 服务端已移回原位：仅在期间未发生重载时原地移除已还原条目并保留原目录拉取时间戳。
    if (!f.loading && f.seq === startSeq && f.targetId === curTargetId && f.area === "history" && f.relPath === curRelPath) {
      f.items = f.items.filter((i) => !restoredSet.has(i.name));
      for (const n of restoredSet) f.selectedNames.delete(n);
      const keptAt = prevFetchedAt || Date.now();
      f.cachedAt = keptAt;
      f.cache.set(filesCacheKey(curTargetId, "history", curRelPath), { items: f.items, fetchedAt: keptAt });
      renderFilesList();
    }
    showFilesNotice(`已将 ${restoredCount} 项还原到 ${restoreCtx.displayPrefix}/`, "ok");
  }

  async function triggerHistoryDelete(itemsToDelete) {
    const f = state.files;
    if (f.area !== "history" || !f.targetId || !itemsToDelete.length || state.isSyncing || f.busyAction) return;
    const curTargetId = f.targetId;
    const curRelPath = f.relPath;
    const prevFetchedAt = f.cachedAt;
    const startSeq = f.seq;
    const target = (state.config.targets || []).find((t) => t.id === curTargetId);
    const previewNames = itemsToDelete.slice(0, 3).map((i) => i.name).join("、");
    const more = itemsToDelete.length > 3 ? ` 等共 ${itemsToDelete.length} 项` : "";
    const rootDisp = formatTargetRootPath(target, "history", false);
    const curPathDisp = curRelPath ? `${rootDisp}/${curRelPath}` : rootDisp;
    const msg = `确认从回收站彻底删除「${previewNames}」${more}吗？\n所在位置：${curPathDisp}/\n此操作将直接释放云端空间且无法撤销。`;
    const ok = await confirmDialog(msg, {
      title: "彻底删除回收站项目",
      okText: "彻底删除",
      danger: true,
    });
    if (!ok) return;

    const removedSet = new Set(itemsToDelete.map((i) => i.name));
    f.busyAction = "delete";
    f.busyNames = removedSet;
    showFilesNotice("", false);
    renderFilesList();

    let deletedCount = null;
    let deleteErr = null;
    try {
      deletedCount = await invoke("delete_history_entries", {
        targetId: curTargetId,
        baseRelPath: curRelPath,
        items: itemsToDelete,
      });
    } catch (err) {
      deleteErr = String(err);
    } finally {
      f.busyAction = "";
      f.busyNames = new Set();
    }

    invalidateFilesCache(curTargetId, "history");

    if (deleteErr) {
      await loadFilesDir(true);
      showFilesNotice(deleteErr, "error");
      return;
    }

    if (!f.loading && f.seq === startSeq && f.targetId === curTargetId && f.area === "history" && f.relPath === curRelPath) {
      f.items = f.items.filter((i) => !removedSet.has(i.name));
      for (const n of removedSet) f.selectedNames.delete(n);
      const keptAt = prevFetchedAt || Date.now();
      f.cachedAt = keptAt;
      f.cache.set(filesCacheKey(curTargetId, "history", curRelPath), { items: f.items, fetchedAt: keptAt });
      renderFilesList();
    }
    showFilesNotice(`已从回收站彻底删除 ${deletedCount} 项`, "ok");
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

  // 配置包导出 / 导入
  function clearExportSecrets() {
    const p1 = $("exp-pass");
    const p2 = $("exp-pass-confirm");
    if (p1) {
      p1.value = "";
      p1.type = "password";
    }
    if (p2) {
      p2.value = "";
      p2.type = "password";
    }
  }

  function clearImportSessionUi() {
    const inp = $("imp-pass");
    if (inp) {
      inp.value = "";
      inp.type = "password";
    }
    const sid = state.pkgImport.preview?.session_id || null;
    state.pkgImport.preview = null;
    state.pkgImport.targetRows = [];
    state.pkgImport.folderRows = [];
    if (sid) {
      invoke("cancel_import_session", { sessionId: sid }).catch(() => {});
    }
  }

  function probeBadgeInfo(probe, isLocalTarget) {
    if (!probe) return { cls: "badge-muted", text: "未探测" };
    switch (probe.status) {
      case "non_empty":
        return { cls: "badge-ok", text: isLocalTarget ? "目录已存在" : "本机已有文件" };
      case "empty":
        return { cls: "badge-warn", text: isLocalTarget ? "空目录（新目标）" : "目录为空" };
      case "needs_confirm":
        return { cls: "badge-warn", text: "网络路径需确认" };
      case "unset":
        return { cls: "badge-danger", text: "未指定路径" };
      case "not_found":
        return { cls: "badge-danger", text: "本机不存在" };
      case "not_directory":
        return { cls: "badge-danger", text: "不是文件夹" };
      case "unreadable":
        return { cls: "badge-danger", text: "无法读取" };
      default:
        return { cls: "badge-danger", text: "路径无效" };
    }
  }

  function isValidProbe(probe) {
    return probe && (probe.status === "empty" || probe.status === "non_empty");
  }

  function pathsOverlapLocal(a, b) {
    const ka = localPathKey(a);
    const kb = localPathKey(b);
    if (!ka || !kb) return false;
    if (ka === kb) return true;
    const ap = ka.endsWith("/") ? ka : `${ka}/`;
    const bp = kb.endsWith("/") ? kb : `${kb}/`;
    return kb.startsWith(ap) || ka.startsWith(bp);
  }

  async function openExportView() {
    await flushSave();
    const cfg = state.config;
    if (!cfg) return;
    state.pkgExport.targetIds = new Set((cfg.targets || []).map((t) => t.id));
    state.pkgExport.folderIds = new Set((cfg.folders || []).map((f) => f.id));
    state.pkgExport.busy = false;
    $("export-error").classList.add("hidden");
    $("exp-inc-crypt").checked = true;
    $("exp-inc-local-paths").checked = true;
    $("exp-inc-prefs").checked = true;
    $("exp-inc-bisync").checked = !!cfg.bisync_target_id;
    clearExportSecrets();
    renderExportView();
    switchView("export");
  }

  function updateExportPassHint() {
    const p1 = $("exp-pass").value;
    const p2 = $("exp-pass-confirm").value;
    const hint = $("exp-pass-hint");
    const chars = Array.from(p1).length;
    if (!p1 && !p2) {
      hint.textContent = "";
      hint.className = "muted text-xs";
      return;
    }
    if (chars < 6) {
      hint.textContent = `当前 ${chars} 位字符，至少需要 6 位（建议 12 位以上或点击「生成」）`;
      hint.className = "text-xs pkg-footer-err";
    } else if (!p1.trim()) {
      hint.textContent = "传输口令不能全是空白字符";
      hint.className = "text-xs pkg-footer-err";
    } else if (/[\u0000-\u001f\u007f]/.test(p1)) {
      hint.textContent = "传输口令不能包含控制字符或换行符";
      hint.className = "text-xs pkg-footer-err";
    } else if (p2 && p1 !== p2) {
      hint.textContent = "两次输入的传输口令不一致";
      hint.className = "text-xs pkg-footer-err";
    } else if (p2 && p1 === p2) {
      hint.textContent = chars >= 12 ? `口令已匹配（${chars} 位）` : `口令已匹配（${chars} 位，建议 12 位以上更安全）`;
      hint.className = "text-xs pkg-footer-ok";
    } else {
      hint.textContent = "请在右侧再次输入同一口令以确认";
      hint.className = "muted text-xs";
    }
  }

  function renderExportView() {
    const cfg = state.config;
    if (!cfg) return;
    const targets = cfg.targets || [];
    const folders = cfg.folders || [];
    const selTgt = state.pkgExport.targetIds;
    const selFld = state.pkgExport.folderIds;
    const incLocalPaths = $("exp-inc-local-paths").checked;

    $("exp-crypt-desc").textContent = cfg.crypt_enabled
      ? `当前已启用端到端加密（主密码：${cfg.crypt_password ? "已设置" : "未填写"} · 盐值：${cfg.crypt_salt ? "已设置" : "未设置"}）`
      : "当前未开启端到端加密（将记录为关闭状态）";

    $("exp-tgt-count").textContent = `${selTgt.size}/${targets.length}`;
    $("btn-exp-tgt-toggle").textContent = selTgt.size === targets.length && targets.length > 0 ? "全不选" : "全选";
    $("btn-exp-tgt-toggle").classList.toggle("hidden", targets.length === 0);

    const tgtBox = $("exp-targets-list");
    if (targets.length === 0) {
      tgtBox.innerHTML = `<div class="muted text-xs" style="padding:4px 2px">当前还没有配置存储目标</div>`;
    } else {
      tgtBox.innerHTML = targets
        .map((t) => {
          const checked = selTgt.has(t.id);
          const isLocal = t.protocol === "local";
          const destText = isLocal && !incLocalPaths ? "（导出时将清空本地盘路径）" : formatDestination(t);
          return `
            <div class="pkg-item-card ${checked ? "" : "unchecked"}">
              <div class="pkg-item-top">
                <label class="pkg-item-head" style="cursor:pointer">
                  <input type="checkbox" class="exp-tgt-chk" data-id="${esc(t.id)}" ${checked ? "checked" : ""} />
                  <strong>${esc(t.name)}</strong>
                  <span class="tag">${esc(t.protocol.toUpperCase())}</span>
                  <span class="tag">${esc(targetBehaviorLabel(t))}</span>
                  ${targetHistoryLimitTag(t) ? `<span class="tag">${esc(targetHistoryLimitTag(t))}</span>` : ""}
                  ${t.enabled ? "" : '<span class="tag">已停用</span>'}
                </label>
              </div>
              <div class="muted text-xs" style="word-break:break-all">${esc(destText)}</div>
            </div>
          `;
        })
        .join("");

      tgtBox.querySelectorAll(".exp-tgt-chk").forEach((el) => {
        el.addEventListener("change", (e) => {
          const id = e.currentTarget.dataset.id;
          if (e.currentTarget.checked) selTgt.add(id);
          else selTgt.delete(id);
          renderExportView();
        });
      });
    }

    $("exp-fld-count").textContent = `${selFld.size}/${folders.length}`;
    $("btn-exp-fld-toggle").textContent = selFld.size === folders.length && folders.length > 0 ? "全不选" : "全选";
    $("btn-exp-fld-toggle").classList.toggle("hidden", folders.length === 0);

    const fldBox = $("exp-folders-list");
    if (folders.length === 0) {
      fldBox.innerHTML = `<div class="muted text-xs" style="padding:4px 2px">当前还没有配置同步文件夹</div>`;
    } else {
      fldBox.innerHTML = folders
        .map((f) => {
          const checked = selFld.has(f.id);
          const hasSpecific = f.target_ids && f.target_ids.length > 0;
          const scopeNames = hasSpecific
            ? targets.filter((t) => f.target_ids.includes(t.id)).map((t) => t.name)
            : [];
          const scopeLabel = hasSpecific ? `指定：${scopeNames.join("、") || "已失效目标"}` : "全部已启用目标";
          let warnHtml = "";
          if (checked && hasSpecific) {
            const keptCount = f.target_ids.filter((id) => selTgt.has(id)).length;
            if (keptCount === 0) {
              warnHtml = `<div class="pkg-inline-note warn">该文件夹指定的存储目标均未被勾选导出；导入时若缺少对应目标，该文件夹将无法导入。</div>`;
            } else if (keptCount < f.target_ids.length) {
              warnHtml = `<div class="pkg-inline-note warn">该文件夹指定的部分目标未被勾选，导入后仅绑定包含在配置包内的目标。</div>`;
            }
          }
          const localText = incLocalPaths ? f.local_dir : "（导出时将清空本地路径，仅保留云端映射名）";
          return `
            <div class="pkg-item-card ${checked ? "" : "unchecked"}">
              <div class="pkg-item-top">
                <label class="pkg-item-head" style="cursor:pointer">
                  <input type="checkbox" class="exp-fld-chk" data-id="${esc(f.id)}" ${checked ? "checked" : ""} />
                  <strong>${esc(f.name)}</strong>
                  <span class="tag">云端: /${esc(f.remote_subdir)}</span>
                  <span class="tag">${esc(scopeLabel)}</span>
                  ${f.enabled ? "" : '<span class="tag">已暂停</span>'}
                </label>
              </div>
              <div class="muted text-xs" style="word-break:break-all">${esc(localText)}</div>
              ${warnHtml}
            </div>
          `;
        })
        .join("");

      fldBox.querySelectorAll(".exp-fld-chk").forEach((el) => {
        el.addEventListener("change", (e) => {
          const id = e.currentTarget.dataset.id;
          if (e.currentTarget.checked) selFld.add(id);
          else selFld.delete(id);
          renderExportView();
        });
      });
    }

    const bisyncTarget = cfg.bisync_target_id
      ? targets.find((t) => t.id === cfg.bisync_target_id)
      : null;
    const bisyncRow = $("exp-bisync-row");
    const bisyncChk = $("exp-inc-bisync");
    if (bisyncTarget) {
      bisyncRow.classList.remove("hidden");
      const targetSelected = selTgt.has(bisyncTarget.id);
      bisyncChk.disabled = !targetSelected;
      if (!targetSelected) bisyncChk.checked = false;
      $("exp-bisync-desc").textContent = targetSelected
        ? `记录双向主盘「${bisyncTarget.name}」（覆盖导入新机时默认关闭开关，核对后再手动开启）`
        : `需先勾选上方主盘目标「${bisyncTarget.name}」才能一并导出双向主盘关联`;
    } else {
      bisyncRow.classList.add("hidden");
      bisyncChk.checked = false;
    }

    const parts = [];
    if ($("exp-inc-crypt").checked) parts.push("加密配置");
    if (selTgt.size > 0) parts.push(`${selTgt.size} 个目标`);
    if (selFld.size > 0) parts.push(`${selFld.size} 个文件夹`);
    if ($("exp-inc-prefs").checked) parts.push("通用偏好");
    if (!bisyncRow.classList.contains("hidden") && bisyncChk.checked) parts.push("双向主盘关联");
    $("exp-summary-text").textContent = parts.length > 0 ? `已选：${parts.join(" · ")}` : "请至少勾选一项要导出的内容";
    $("btn-exp-submit").disabled = state.pkgExport.busy || parts.length === 0;
    updateExportPassHint();
  }

  async function submitExport() {
    if (state.pkgExport.busy) return;
    const errBox = $("export-error");
    const showErr = (msg) => {
      errBox.textContent = msg;
      errBox.classList.remove("hidden");
    };
    errBox.classList.add("hidden");

    const pass1 = $("exp-pass").value;
    const pass2 = $("exp-pass-confirm").value;
    const chars = Array.from(pass1).length;
    if (chars < 6) return showErr("传输口令至少需要 6 个字符（建议使用 12 位以上或点击「生成」）");
    if (!pass1.trim()) return showErr("传输口令不能全是空白字符");
    if (/[\u0000-\u001f\u007f]/.test(pass1)) return showErr("传输口令不能包含控制字符或换行符");
    if (pass1 !== pass2) return showErr("两次输入的传输口令不一致，请核对后重试");

    const includeCrypt = $("exp-inc-crypt").checked;
    const targetIds = Array.from(state.pkgExport.targetIds);
    const folderIds = Array.from(state.pkgExport.folderIds);
    const includePreferences = $("exp-inc-prefs").checked;
    const includeBisync = !$("exp-bisync-row").classList.contains("hidden") && $("exp-inc-bisync").checked;
    const includeLocalPaths = $("exp-inc-local-paths").checked;

    if (!includeCrypt && targetIds.length === 0 && folderIds.length === 0 && !includePreferences && !includeBisync) {
      return showErr("请至少勾选一项要导出的配置内容");
    }

    await flushSave();
    const today = new Date().toISOString().slice(0, 10);
    let savePath;
    try {
      savePath = await saveDialog({
        title: "保存 RcloneFlash 加密配置包",
        defaultPath: `rcloneflash-${today}.rfcfg`,
        filters: [{ name: "RcloneFlash 加密配置包", extensions: ["rfcfg"] }],
      });
    } catch (err) {
      return showErr(`打开保存对话框失败: ${err}`);
    }
    if (typeof savePath !== "string" || !savePath) return;

    state.pkgExport.busy = true;
    const btn = $("btn-exp-submit");
    btn.disabled = true;
    btn.textContent = "正在加密导出...";
    try {
      const summary = await invoke("export_config_package", {
        req: {
          path: savePath,
          passphrase: pass1,
          include_crypt: includeCrypt,
          target_ids: targetIds,
          folder_ids: folderIds,
          include_preferences: includePreferences,
          include_bisync: includeBisync,
          include_local_paths: includeLocalPaths,
        },
      });
      clearExportSecrets();
      const details = [];
      if (summary.included_crypt) details.push("加密配置");
      if (summary.target_count > 0) details.push(`${summary.target_count} 个存储目标`);
      if (summary.folder_count > 0) details.push(`${summary.folder_count} 个同步文件夹`);
      if (summary.included_preferences) details.push("通用偏好");
      state.keepPkgMsgOnce = true;
      switchView("settings");
      const msgEl = $("set-pkg-msg");
      msgEl.className = "alert alert-ok";
      msgEl.textContent = `已导出加密配置包（${details.join("、")}，${formatBytes(summary.bytes_written)}）：${summary.path}`;
      msgEl.classList.remove("hidden");
    } catch (err) {
      showErr(String(err));
    } finally {
      state.pkgExport.busy = false;
      btn.textContent = "选择保存位置并导出";
      renderExportView();
    }
  }

  async function openImportView() {
    await flushSave();
    clearImportSessionUi();
    state.pkgImport.filePath = "";
    state.pkgImport.mode = "merge";
    state.pkgImport.busy = false;
    $("import-error").classList.add("hidden");
    $("imp-file-path").value = "";
    $("imp-pass").value = "";
    $("imp-step-unlock").classList.remove("hidden");
    $("imp-unlocked-bar").classList.add("hidden");
    $("imp-step-preview").classList.add("hidden");
    $("imp-footer").classList.add("hidden");
    switchView("import");
  }

  async function inspectPackageFile() {
    if (state.pkgImport.busy) return;
    const errBox = $("import-error");
    errBox.classList.add("hidden");
    const path = state.pkgImport.filePath.trim();
    const passphrase = $("imp-pass").value;
    if (!path) {
      errBox.textContent = "请先选择一个 .rfcfg 加密配置包文件";
      errBox.classList.remove("hidden");
      return;
    }
    if (!passphrase) {
      errBox.textContent = "请输入导出时设置的传输口令";
      errBox.classList.remove("hidden");
      return;
    }

    state.pkgImport.busy = true;
    const btn = $("btn-imp-inspect");
    btn.disabled = true;
    btn.textContent = "正在解密...";
    try {
      const preview = await invoke("inspect_config_package", { path, passphrase });
      $("imp-pass").value = "";
      $("imp-pass").type = "password";
      const pi = state.pkgImport;
      pi.preview = preview;
      pi.mode = "merge";
      pi.cryptTouched = false;
      pi.prefsTouched = false;
      pi.pauseEmpty = true;
      const isFreshMachine = preview.current.target_count === 0 && preview.current.folder_count === 0;
      pi.importCrypt = !!(
        preview.crypt &&
        !(preview.crypt.differs_from_current && preview.crypt.current_has_targets)
      );
      pi.importPrefs = !!(preview.preferences && isFreshMachine);
      pi.importBisync = !!preview.bisync;
      pi.targetRows = (preview.targets || []).map((t) => ({
        ...t,
        checked: true,
        localDir: t.remote_dir || "",
        probe: t.local_probe || null,
      }));
      pi.folderRows = (preview.folders || []).map((f) => ({
        ...f,
        checked: true,
        localDir: f.local_dir || "",
        remoteSubdir: f.remote_subdir || "",
        probe: f.dir_probe,
      }));

      $("imp-step-unlock").classList.add("hidden");
      $("imp-unlocked-bar").classList.remove("hidden");
      const exportedTime = preview.exported_at ? preview.exported_at.replace("T", " ").slice(0, 19) : "未知时间";
      $("imp-unlocked-meta").textContent = `已解密：${folderName(path) || path} · 导出时间 ${exportedTime} · RcloneFlash v${preview.app_version || "?"}`;
      $("imp-step-preview").classList.remove("hidden");
      $("imp-footer").classList.remove("hidden");
      renderImportPreview();
    } catch (err) {
      errBox.textContent = String(err);
      errBox.classList.remove("hidden");
    } finally {
      state.pkgImport.busy = false;
      btn.disabled = false;
      btn.textContent = "解密并预览";
    }
  }

  function evaluateImportValidation() {
    const pi = state.pkgImport;
    const preview = pi.preview;
    if (!preview) return { ok: false, firstError: "未加载配置包", targetErrors: {}, folderErrors: {}, summaryText: "" };

    const targetErrors = {};
    const folderErrors = {};
    let firstError = "";
    const setFirst = (msg) => {
      if (!firstError) firstError = msg;
    };

    if (state.isSyncing) {
      setFirst("当前正在执行同步或还原，请等待完成后再导入");
    }

    const checkedTargets = pi.targetRows.filter((t) => t.checked);
    const checkedFolders = pi.folderRows.filter((f) => f.checked);
    const checkedTargetIds = new Set(checkedTargets.map((t) => t.id));
    const hasBisyncOption =
      pi.mode === "overwrite" &&
      preview.bisync &&
      preview.bisync.target_id &&
      checkedTargetIds.has(preview.bisync.target_id) &&
      pi.importBisync;

    if (
      !pi.importCrypt &&
      checkedTargets.length === 0 &&
      checkedFolders.length === 0 &&
      !pi.importPrefs &&
      !hasBisyncOption
    ) {
      setFirst("请至少勾选一项要导入的内容");
    }

    const localTargetDirs = [];
    if (pi.mode === "merge") {
      for (const t of state.config.targets || []) {
        if (t.protocol === "local" && t.remote_dir) {
          localTargetDirs.push({ name: t.name, dir: t.remote_dir });
        }
      }
    }

    for (const t of checkedTargets) {
      if (t.is_local) {
        if (!isValidProbe(t.probe)) {
          const msg = `本地目标路径无效：${t.probe?.message || "请点击「选择目录」"}`;
          targetErrors[t.id] = msg;
          setFirst(`目标「${t.name}」${msg}`);
        } else {
          localTargetDirs.push({ name: t.name, dir: t.localDir });
        }
      }
    }

    const usedSubdirs = new Set(
      pi.mode === "merge" ? (preview.current.existing_subdirs || []).map((s) => s.toLowerCase()) : []
    );
    const usedLocalDirs = new Set(
      pi.mode === "merge" ? (preview.current.existing_local_dirs || []).map((p) => localPathKey(p)) : []
    );

    if (pi.mode === "merge") {
      for (const f of state.config.folders || []) {
        for (const lt of localTargetDirs) {
          if (pathsOverlapLocal(f.local_dir, lt.dir)) {
            setFirst(`本机已有文件夹「${f.name}」与本地目标「${lt.name}」路径重叠`);
          }
        }
      }
    }

    for (const f of checkedFolders) {
      const errs = [];
      if (!isValidProbe(f.probe)) {
        errs.push(f.probe?.message || "请点击「选择目录」指定当前电脑的有效路径");
      } else {
        const key = localPathKey(f.localDir);
        if (usedLocalDirs.has(key)) {
          errs.push("该本地路径与已有或其它勾选的文件夹重复");
        } else {
          usedLocalDirs.add(key);
        }
        for (const lt of localTargetDirs) {
          if (pathsOverlapLocal(f.localDir, lt.dir)) {
            errs.push(`与本地存储目标「${lt.name}」路径重叠`);
            break;
          }
        }
      }

      const rawSub = (f.remoteSubdir || "").trim();
      const cleanedSub = cleanSubdir(rawSub);
      if (!rawSub || !cleanedSub || rawSub !== cleanedSub) {
        errs.push("云端映射名只能是单层合法目录名");
      } else if (usedSubdirs.has(cleanedSub.toLowerCase())) {
        errs.push(`云端映射名「${cleanedSub}」与已有文件夹重名，请修改映射名或取消勾选`);
      } else {
        usedSubdirs.add(cleanedSub.toLowerCase());
      }

      if (f.target_scope_kind === "selected") {
        const surviving = (f.target_ids || []).filter((id) => checkedTargetIds.has(id));
        if (surviving.length === 0) {
          errs.push("该文件夹指定的存储目标均未勾选，请先勾选对应目标或取消勾选此文件夹");
        }
      }

      if (errs.length > 0) {
        folderErrors[f.id] = errs.join("；");
        setFirst(`文件夹「${f.name}」：${errs[0]}`);
      }
    }

    const parts = [];
    if (pi.importCrypt) parts.push("加密配置");
    if (checkedTargets.length > 0) parts.push(`${checkedTargets.length} 个目标`);
    if (checkedFolders.length > 0) parts.push(`${checkedFolders.length} 个文件夹`);
    if (pi.importPrefs) parts.push("通用偏好");
    if (hasBisyncOption) parts.push("预选双向主盘");

    return {
      ok: !firstError,
      firstError,
      targetErrors,
      folderErrors,
      summaryText: parts.length > 0 ? `准备${pi.mode === "overwrite" ? "覆盖" : "合并"}导入：${parts.join(" · ")}` : "",
    };
  }

  function refreshImportValidationOnly() {
    const pi = state.pkgImport;
    if (!pi.preview) return;
    const v = evaluateImportValidation();

    for (const t of pi.targetRows) {
      const card = document.querySelector(`#imp-targets-list [data-imp-tgt="${CSS.escape(t.id)}"]`);
      if (!card) continue;
      const errMsg = t.checked ? v.targetErrors[t.id] || "" : "";
      card.classList.toggle("has-error", !!errMsg);
      const errSlot = card.querySelector(".imp-tgt-err");
      if (errSlot) {
        errSlot.textContent = errMsg;
        errSlot.classList.toggle("hidden", !errMsg);
      }
    }

    for (const f of pi.folderRows) {
      const card = document.querySelector(`#imp-folders-list [data-imp-fld="${CSS.escape(f.id)}"]`);
      if (!card) continue;
      const errMsg = f.checked ? v.folderErrors[f.id] || "" : "";
      card.classList.toggle("has-error", !!errMsg);
      const errSlot = card.querySelector(".imp-fld-err");
      if (errSlot) {
        errSlot.textContent = errMsg;
        errSlot.classList.toggle("hidden", !errMsg);
      }
    }

    const statusEl = $("imp-footer-status");
    if (v.ok) {
      statusEl.textContent = v.summaryText;
      statusEl.className = "text-xs pkg-footer-ok";
    } else {
      statusEl.textContent = v.firstError;
      statusEl.className = "text-xs pkg-footer-err";
    }
    $("btn-imp-apply").disabled = pi.busy || !v.ok;
  }

  function renderImportPreview() {
    const pi = state.pkgImport;
    const preview = pi.preview;
    if (!preview) return;

    $("btn-imp-mode-merge").classList.toggle("active", pi.mode === "merge");
    $("btn-imp-mode-overwrite").classList.toggle("active", pi.mode === "overwrite");

    const modeWarn = $("imp-mode-warn");
    const checkedTargetsCount = pi.targetRows.filter((t) => t.checked).length;
    if (pi.mode === "overwrite" && (preview.current.target_count > 0 || preview.current.folder_count > 0)) {
      modeWarn.className = "alert alert-danger";
      modeWarn.textContent = `覆盖模式将替换本机现有的 ${preview.current.target_count} 个存储目标和 ${preview.current.folder_count} 个同步文件夹（仅更新软件配置，不会删除本地或云端已有文件）。`;
      modeWarn.classList.remove("hidden");
    } else if (pi.mode === "merge" && preview.current.has_all_scope_folders && checkedTargetsCount > 0) {
      modeWarn.className = "alert alert-info";
      modeWarn.textContent = "提示：本机已有设为「全部目标」的文件夹，新增目标启用后也会纳入它们的同步范围；如不需要，可在导入后为旧文件夹改为「仅同步到指定目标」。";
      modeWarn.classList.remove("hidden");
    } else {
      modeWarn.classList.add("hidden");
    }

    // 加密配置区
    const cryptRow = $("imp-crypt-toggle-row");
    const cryptAlert = $("imp-crypt-alert");
    const cryptChk = $("imp-inc-crypt");
    if (preview.crypt) {
      cryptRow.classList.remove("hidden");
      $("imp-crypt-title").textContent = preview.crypt.enabled
        ? "导入端到端加密配置（已启用）"
        : "导入端到端加密配置（未开启加密）";
      $("imp-crypt-desc").textContent = preview.crypt.enabled
        ? `主密码：${preview.crypt.has_password ? "已包含" : "未设置"} · 盐值：${preview.crypt.has_salt ? "已包含" : "未设置"}`
        : "配置包内记录为不启用加密";
      cryptChk.checked = pi.importCrypt;
      if (pi.mode === "merge" && preview.crypt.differs_from_current && preview.crypt.current_has_targets) {
        cryptAlert.className = "alert alert-warn";
        cryptAlert.textContent = pi.importCrypt
          ? "警告：你勾选了替换本机加密配置。覆盖后本机原有存储目标上的旧密文将无法用新密码解密，请确认后再提交。"
          : "检测到配置包的加密配置与本机不同，已默认取消勾选以保护本机现有目标；若导入依赖包内密钥的新目标，建议改用「完整覆盖」或先核对两套密钥是否一致。";
        cryptAlert.classList.remove("hidden");
      } else {
        cryptAlert.classList.add("hidden");
      }
    } else {
      cryptRow.classList.add("hidden");
      pi.importCrypt = false;
      cryptChk.checked = false;
      if (preview.source_crypt_enabled) {
        cryptAlert.className = "alert alert-warn";
        cryptAlert.textContent = "该配置包未导出加密主密码，但原配置启用了端到端加密；导入目标后请到设置页补填一致的加密主密码再执行同步。";
        cryptAlert.classList.remove("hidden");
      } else {
        cryptAlert.className = "alert alert-info";
        cryptAlert.textContent = "该配置包未包含加密配置区块。";
        cryptAlert.classList.remove("hidden");
      }
    }

    // 存储目标区
    const tgtSec = $("imp-targets-section");
    const tgtBox = $("imp-targets-list");
    if (pi.targetRows.length === 0) {
      tgtSec.classList.add("hidden");
    } else {
      tgtSec.classList.remove("hidden");
      $("imp-tgt-count").textContent = `${checkedTargetsCount}/${pi.targetRows.length}`;
      $("btn-imp-tgt-toggle").textContent = checkedTargetsCount === pi.targetRows.length ? "全不选" : "全选";
      tgtBox.innerHTML = pi.targetRows
        .map((t) => {
          const badge = t.is_local ? probeBadgeInfo(t.probe, true) : null;
          const hostWarnHtml =
            t.host_option_warnings && t.host_option_warnings.length > 0
              ? `<div class="pkg-inline-note warn">包含与本机环境相关的参数（${esc(t.host_option_warnings.join("、"))}），导入后请到目标编辑页确认在新电脑上可用。</div>`
              : "";
          const localRowHtml = t.is_local
            ? `
              <div class="pkg-path-row">
                <input type="text" readonly value="${esc(t.localDir)}" placeholder="未设置本机目标目录，请点击右侧选择" />
                <button type="button" class="btn btn-secondary btn-xs act-imp-pick-tgt" data-id="${esc(t.id)}">选择目录</button>
              </div>
            `
            : `<div class="muted text-xs" style="word-break:break-all">${esc(t.destination)}</div>`;
          return `
            <div class="pkg-item-card ${t.checked ? "" : "unchecked"}" data-imp-tgt="${esc(t.id)}">
              <div class="pkg-item-top">
                <label class="pkg-item-head" style="cursor:pointer">
                  <input type="checkbox" class="imp-tgt-chk" data-id="${esc(t.id)}" ${t.checked ? "checked" : ""} />
                  <strong>${esc(t.name)}</strong>
                  <span class="tag">${esc(t.protocol.toUpperCase())}</span>
                  <span class="tag">${esc(t.behavior_label || targetBehaviorLabel(t))}</span>
                  ${targetHistoryLimitTag(t) ? `<span class="tag">${esc(targetHistoryLimitTag(t))}</span>` : ""}
                  ${t.enabled ? "" : '<span class="tag">原状态：停用</span>'}
                </label>
                ${badge ? `<span class="badge ${badge.cls}">${esc(badge.text)}</span>` : ""}
              </div>
              ${localRowHtml}
              ${hostWarnHtml}
              <div class="pkg-inline-note err imp-tgt-err hidden"></div>
            </div>
          `;
        })
        .join("");

      tgtBox.querySelectorAll(".imp-tgt-chk").forEach((el) => {
        el.addEventListener("change", (e) => {
          const row = pi.targetRows.find((x) => x.id === e.currentTarget.dataset.id);
          if (row) {
            row.checked = e.currentTarget.checked;
            renderImportPreview();
          }
        });
      });

      tgtBox.querySelectorAll(".act-imp-pick-tgt").forEach((el) => {
        el.addEventListener("click", async (e) => {
          const row = pi.targetRows.find((x) => x.id === e.currentTarget.dataset.id);
          if (!row) return;
          try {
            const picked = await openDialog({ directory: true, multiple: false, title: `选择本地目标「${row.name}」的目录` });
            if (typeof picked !== "string" || !picked) return;
            row.localDir = picked;
            row.probe = await invoke("probe_local_dir", { path: picked });
            renderImportPreview();
          } catch (err) {
            showToast(String(err));
          }
        });
      });
    }

    // 同步文件夹区
    const fldSec = $("imp-folders-section");
    const fldBox = $("imp-folders-list");
    const checkedFoldersCount = pi.folderRows.filter((f) => f.checked).length;
    const checkedTargetIds = new Set(pi.targetRows.filter((t) => t.checked).map((t) => t.id));
    if (pi.folderRows.length === 0) {
      fldSec.classList.add("hidden");
    } else {
      fldSec.classList.remove("hidden");
      $("imp-fld-count").textContent = `${checkedFoldersCount}/${pi.folderRows.length}`;
      $("btn-imp-fld-toggle").textContent = checkedFoldersCount === pi.folderRows.length ? "全不选" : "全选";
      fldBox.innerHTML = pi.folderRows
        .map((f) => {
          const badge = probeBadgeInfo(f.probe, false);
          let scopeTag = "全部已启用目标";
          if (f.target_scope_kind === "selected") {
            const names = pi.targetRows
              .filter((t) => f.target_ids.includes(t.id) && t.checked)
              .map((t) => t.name);
            scopeTag = names.length > 0 ? `指定：${names.join("、")}` : "指定目标未勾选";
          } else if (pi.mode === "merge" && preview.current.target_count > 0 && checkedTargetsCount > 0) {
            scopeTag = "仅同步到本次导入的目标";
          }
          const emptyWarnHtml =
            f.checked && f.probe?.status === "empty"
              ? `<div class="pkg-inline-note warn">本地目录为空：镜像同步前请先在顶栏「云盘 → 同步目录」把云端文件下载回本地，避免空目录覆盖云端。</div>`
              : "";
          return `
            <div class="pkg-item-card ${f.checked ? "" : "unchecked"}" data-imp-fld="${esc(f.id)}">
              <div class="pkg-item-top">
                <label class="pkg-item-head" style="cursor:pointer">
                  <input type="checkbox" class="imp-fld-chk" data-id="${esc(f.id)}" ${f.checked ? "checked" : ""} />
                  <strong>${esc(f.name)}</strong>
                  <span class="tag">${esc(scopeTag)}</span>
                  ${(f.include_subdirs || []).length ? `<span class="tag tag-accent">仅 ${f.include_subdirs.length} 个子目录</span>` : ""}
                  ${f.enabled ? "" : '<span class="tag">原状态：暂停</span>'}
                </label>
                <span class="badge ${badge.cls}">${esc(badge.text)}</span>
              </div>
              <div class="pkg-path-row">
                <input type="text" readonly value="${esc(f.localDir)}" placeholder="未设置本机路径，请点击右侧选择目录" />
                <button type="button" class="btn btn-secondary btn-xs act-imp-pick-fld" data-id="${esc(f.id)}">选择目录</button>
              </div>
              <div class="pkg-subdir-row">
                <span>云端映射：<code>sync/</code></span>
                <input type="text" class="imp-fld-subdir" data-id="${esc(f.id)}" value="${esc(f.remoteSubdir)}" placeholder="单层目录名" />
              </div>
              ${emptyWarnHtml}
              <div class="pkg-inline-note err imp-fld-err hidden"></div>
            </div>
          `;
        })
        .join("");

      fldBox.querySelectorAll(".imp-fld-chk").forEach((el) => {
        el.addEventListener("change", (e) => {
          const row = pi.folderRows.find((x) => x.id === e.currentTarget.dataset.id);
          if (row) {
            row.checked = e.currentTarget.checked;
            renderImportPreview();
          }
        });
      });

      fldBox.querySelectorAll(".act-imp-pick-fld").forEach((el) => {
        el.addEventListener("click", async (e) => {
          const row = pi.folderRows.find((x) => x.id === e.currentTarget.dataset.id);
          if (!row) return;
          try {
            const picked = await openDialog({ directory: true, multiple: false, title: `选择文件夹「${row.name}」的本机目录` });
            if (typeof picked !== "string" || !picked) return;
            row.localDir = picked;
            row.probe = await invoke("probe_local_dir", { path: picked });
            renderImportPreview();
          } catch (err) {
            showToast(String(err));
          }
        });
      });

      fldBox.querySelectorAll(".imp-fld-subdir").forEach((el) => {
        el.addEventListener("input", (e) => {
          const row = pi.folderRows.find((x) => x.id === e.currentTarget.dataset.id);
          if (row) {
            row.remoteSubdir = e.currentTarget.value;
            refreshImportValidationOnly();
          }
        });
      });
    }

    // 通用偏好与保护选项
    const prefsRow = $("imp-prefs-row");
    if (preview.preferences) {
      prefsRow.classList.remove("hidden");
      const p = preview.preferences;
      $("imp-prefs-desc").textContent = `防抖 ${p.debounce_seconds}s · 定时 ${p.sync_interval_minutes > 0 ? `每 ${p.sync_interval_minutes} 分钟` : "关闭"} · 日志 ${p.max_history_records} 条 · 主题 ${p.theme}`;
      $("imp-inc-prefs").checked = pi.importPrefs;
    } else {
      prefsRow.classList.add("hidden");
      pi.importPrefs = false;
    }

    const bisyncRow = $("imp-bisync-row");
    const canPreselectBisync =
      pi.mode === "overwrite" &&
      preview.bisync &&
      preview.bisync.target_id &&
      checkedTargetIds.has(preview.bisync.target_id);
    if (canPreselectBisync) {
      bisyncRow.classList.remove("hidden");
      $("imp-bisync-title").textContent = `预选双向主盘「${preview.bisync.target_name || "主盘"}」`;
      $("imp-inc-bisync").checked = pi.importBisync;
    } else {
      bisyncRow.classList.add("hidden");
    }

    const pauseEmptyRow = $("imp-pause-empty-row");
    pauseEmptyRow.classList.toggle("hidden", checkedFoldersCount === 0);
    $("imp-pause-empty").checked = pi.pauseEmpty;

    refreshImportValidationOnly();
  }

  async function applyImport() {
    const pi = state.pkgImport;
    if (pi.busy || !pi.preview) return;
    const errBox = $("import-error");
    errBox.classList.add("hidden");

    const v = evaluateImportValidation();
    if (!v.ok) {
      errBox.textContent = v.firstError;
      errBox.classList.remove("hidden");
      return;
    }

    if (pi.mode === "overwrite" && (pi.preview.current.target_count > 0 || pi.preview.current.folder_count > 0)) {
      const confirmed = await confirmDialog(
        `确认覆盖当前配置吗？本机现有的 ${pi.preview.current.target_count} 个存储目标和 ${pi.preview.current.folder_count} 个同步文件夹将被替换（不会删除磁盘和云端文件）。`,
        { title: "确认覆盖当前配置", okText: "确认覆盖", danger: true }
      );
      if (!confirmed) return;
    }

    if (
      pi.mode === "merge" &&
      pi.importCrypt &&
      pi.preview.crypt?.differs_from_current &&
      pi.preview.crypt?.current_has_targets
    ) {
      const confirmed = await confirmDialog(
        "你勾选了在合并模式中替换本机端到端加密配置。\n替换后，本机原有存储目标上已加密的云端文件将无法再用新密码解密。\n确认继续替换本机加密配置吗？",
        { title: "确认替换加密配置", okText: "确认替换", danger: true }
      );
      if (!confirmed) return;
    }

    await flushSave();
    pi.busy = true;
    const btn = $("btn-imp-apply");
    btn.disabled = true;
    btn.textContent = "正在导入...";
    try {
      const checkedTargets = pi.targetRows.filter((t) => t.checked);
      const checkedFolders = pi.folderRows.filter((f) => f.checked);
      const checkedTargetIds = new Set(checkedTargets.map((t) => t.id));
      const payload = await invoke("apply_config_import", {
        req: {
          session_id: pi.preview.session_id,
          mode: pi.mode,
          import_crypt: pi.importCrypt,
          targets: checkedTargets.map((t) => ({
            id: t.id,
            remote_dir_override: t.is_local ? t.localDir : null,
          })),
          folders: checkedFolders.map((f) => ({
            id: f.id,
            local_dir: f.localDir,
            remote_subdir: f.remoteSubdir.trim(),
          })),
          import_preferences: pi.importPrefs,
          import_bisync:
            pi.mode === "overwrite" &&
            !!pi.preview.bisync?.target_id &&
            checkedTargetIds.has(pi.preview.bisync.target_id) &&
            pi.importBisync,
          pause_empty_folders: pi.pauseEmpty,
        },
      });

      state.saveSeq++;
      state.configRev++;
      state.config = payload.config;
      state.history = payload.history || state.history;
      state.isReady = payload.is_ready;
      state.rcloneInfo = payload.rclone_info;
      state.targetTestCache = {};
      invalidateFilesCache();
      pi.preview = null;

      applyTheme(state.config.theme || "system");
      renderAllMain();

      const s = payload.summary;
      const parts = [];
      if (s.imported_crypt) parts.push("加密配置");
      if (s.imported_targets > 0) parts.push(`${s.imported_targets} 个目标`);
      if (s.imported_folders > 0) parts.push(`${s.imported_folders} 个文件夹`);
      if (s.imported_preferences) parts.push("通用偏好");
      let text = `导入完成：已写入 ${parts.join("、")}。`;
      if (s.paused_empty_folders > 0) {
        text += `其中 ${s.paused_empty_folders} 个空目录文件夹已设为暂停，请先到顶栏「云盘 → 同步目录」下载文件后再开启同步。`;
      }
      if (s.bisync_preselected) {
        text += "双向主盘已预选并默认关闭，核对后再开启。";
      }

      state.keepPkgMsgOnce = true;
      switchView("settings");
      const msgEl = $("set-pkg-msg");
      msgEl.className = s.paused_empty_folders > 0 ? "alert alert-warn" : "alert alert-ok";
      msgEl.textContent = text;
      msgEl.classList.remove("hidden");
    } catch (err) {
      errBox.textContent = String(err);
      errBox.classList.remove("hidden");
    } finally {
      pi.busy = false;
      btn.textContent = "确认导入配置";
      refreshImportValidationOnly();
    }
  }

  // 页面事件
  function bindStaticEvents() {
    window.matchMedia?.("(prefers-color-scheme: dark)")?.addEventListener("change", () => {
      if (state.config && state.config.theme === "system") applyTheme("system");
    });

    document.addEventListener("keydown", (e) => {
      if (activeConfirmResolve) return;
      if (e.key === "Escape" && (state.activeView === "files" || state.activeView === "guide")) {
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
    $("btn-open-files").addEventListener("click", () => openFilesView(null));
    $("btn-open-guide").addEventListener("click", () => switchView("guide"));
    $("btn-settings-back").addEventListener("click", () => switchView("dashboard"));
    $("btn-guide-back").addEventListener("click", () => switchView("dashboard"));
    $("btn-guide-go-settings").addEventListener("click", () => switchView("settings"));
    $("btn-guide-go-target").addEventListener("click", () => openTargetEditor(null));
    $("btn-onboarding-guide").addEventListener("click", () => switchView("guide"));
    $("btn-onboarding-setup").addEventListener("click", () => switchView("settings"));
    $("btn-target-back").addEventListener("click", leaveTargetEditor);
    $("btn-target-cancel").addEventListener("click", leaveTargetEditor);
    $("btn-files-back").addEventListener("click", () => switchView("dashboard"));

    $("btn-sync-primary").addEventListener("click", () => {
      if (state.isSyncing) {
        invoke("cancel_active_job").catch(showToast);
      } else {
        invoke("start_sync_all").catch(showToast);
      }
    });

    $("btn-dash-add-folder").addEventListener("click", () => openFolderEditor(null));
    $("folders-container").addEventListener("click", async (event) => {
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
      if (action === "delete" && await confirmDialog(`移除「${folder.name}」的同步配置？本地和云端文件都会保留。`, { title: "删除同步文件夹", okText: "移除配置", danger: true })) {
        state.config.folders = state.config.folders.filter((item) => item.id !== folderId);
        renderFolders();
        void persistConfigImmediate();
      }
    });
    $("folders-container").addEventListener("change", (event) => {
      const input = event.target.closest("[data-action=toggle]");
      if (!input) return;
      const folderId = input.closest("[data-folder-id]").dataset.folderId;
      const folder = state.config.folders.find((item) => item.id === folderId);
      folder.enabled = input.checked;
      renderFolders();
      void persistConfigImmediate();
    });
    for (const id of ["btn-folder-back", "btn-folder-cancel"]) {
      $(id).addEventListener("click", () => leaveFolderEditor().catch(showToast));
    }
    $("btn-fld-save").addEventListener("click", () => saveFolderEditor().catch(showToast));
    $("fld-local-dir").addEventListener("input", () => {
      updateFolderPreview();
      const editor = state.folderEditor;
      if (editor && $("fld-scope-subdirs").checked) {
        if (editor.subdirDebounce) clearTimeout(editor.subdirDebounce);
        editor.subdirDebounce = setTimeout(() => void loadFolderSubdirs(true), 250);
      }
    });
    $("fld-remote-subdir").addEventListener("input", updateFolderPreview);
    for (const id of ["fld-scope-all", "fld-scope-subdirs"]) {
      $(id).addEventListener("change", () => {
        renderFolderSubdirs();
        updateFolderPreview();
        if ($("fld-scope-subdirs").checked) {
          void loadFolderSubdirs(false);
        }
      });
    }
    $("btn-fld-subdir-refresh").addEventListener("click", () => void loadFolderSubdirs(true));
    $("fld-subdir-list").addEventListener("change", (event) => {
      const chk = event.target.closest("input.fld-subdir-chk");
      const editor = state.folderEditor;
      if (!chk || !editor) return;
      if (chk.checked) editor.selectedSubdirs.add(chk.value);
      else editor.selectedSubdirs.delete(chk.value);
      renderFolderSubdirs();
      updateFolderPreview();
    });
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
        if ($("fld-scope-subdirs").checked) {
          void loadFolderSubdirs(true);
        }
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

    $("btn-dash-import").addEventListener("click", async () => {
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
        showToast(`已导入并保存 ${imported.length} 个存储目标`);
      } catch (err) {
        showToast(String(err));
      }
    });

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
    bindClampedInt("set-history-limit", 1, 2000, 50, () => state.config.max_history_records, (v) => (state.config.max_history_records = v));

    $("set-crypt-enabled").addEventListener("change", (e) => {
      state.config.crypt_enabled = e.currentTarget.checked;
      $("crypt-fields-wrap").classList.toggle("hidden", !state.config.crypt_enabled);
      invalidateFilesCache();
      persistConfigImmediate();
    });
    $("set-crypt-pass").addEventListener("input", (e) => {
      state.config.crypt_password = e.currentTarget.value;
      invalidateFilesCache();
      scheduleAutoSave();
    });
    $("set-crypt-salt").addEventListener("input", (e) => {
      state.config.crypt_salt = e.currentTarget.value;
      invalidateFilesCache();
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
        invalidateFilesCache();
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
        invalidateFilesCache();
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

    $("btn-tgt-save").addEventListener("click", async () => {
      const saveBtn = $("btn-tgt-save");
      if (saveBtn.disabled) return;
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

      const idx = state.config.targets.findIndex((t) => t.id === draft.id);
      const prevTarget = idx >= 0 ? JSON.parse(JSON.stringify(state.config.targets[idx])) : null;
      const endpointChanged =
        !prevTarget ||
        prevTarget.protocol !== draft.protocol ||
        prevTarget.remote_dir !== draft.remote_dir ||
        JSON.stringify(prevTarget.options || {}) !== JSON.stringify(draft.options || {});

      delete state.targetTestCache[draft.id];
      invalidateFilesCache(draft.id);
      if (idx >= 0) state.config.targets[idx] = draft;
      else state.config.targets.push(draft);

      saveBtn.disabled = true;
      let saved = false;
      try {
        saved = await persistConfigImmediate();
      } finally {
        saveBtn.disabled = false;
      }
      if (saved === false) {
        // 落盘失败时回滚内存修改，防止前后端配置失步
        if (idx >= 0 && prevTarget) state.config.targets[idx] = prevTarget;
        else if (idx < 0) state.config.targets.pop();
        return showFormErr("保存存储目标配置失败，请重试");
      }

      renderAllMain();
      const retView = state.targetReturnView || "dashboard";
      switchView(retView);
      if (retView === "files") {
        const sel = $("files-target-select");
        if (sel) {
          sel.innerHTML = (state.config.targets || [])
            .map((t) => `<option value="${esc(t.id)}">${esc(t.name)} (${esc(t.protocol)})</option>`)
            .join("");
          sel.value = state.files.targetId;
        }
        // 目标配置已变更：立即清空旧条目与勾选并重新拉取，防止对修改后的新目标误发旧列表操作
        if (state.files.targetId === draft.id) {
          state.files.items = [];
          state.files.selectedNames = new Set();
          state.files.cachedAt = 0;
          state.files.fromCache = false;
          if (endpointChanged) {
            state.files.relPath = "";
          }
        }
        renderFilesRecyclePill();
        void loadFilesDir(true);
      }
    });

    $("tgt-sync-deletions").addEventListener("change", (e) => {
      if (state.editor.draft) state.editor.draft.sync_deletions = e.currentTarget.checked;
    });
    $("tgt-history-enabled").addEventListener("change", (e) => {
      if (!state.editor.draft) return;
      state.editor.draft.history_enabled = e.currentTarget.checked;
      $("tgt-history-limits").classList.toggle("hidden", !state.editor.draft.history_enabled);
    });
    $("tgt-history-max-versions").addEventListener("input", (e) => {
      if (!state.editor.draft) return;
      const v = parseInt(e.currentTarget.value, 10);
      state.editor.draft.history_max_versions = Number.isFinite(v) ? Math.max(0, Math.min(500, v)) : 0;
    });
    $("tgt-history-retention-days").addEventListener("input", (e) => {
      if (!state.editor.draft) return;
      const v = parseInt(e.currentTarget.value, 10);
      state.editor.draft.history_retention_days = Number.isFinite(v) ? Math.max(0, Math.min(3650, v)) : 0;
    });
    $("tgt-transfers").addEventListener("input", (e) => {
      if (!state.editor.draft) return;
      const v = parseInt(e.currentTarget.value, 10);
      state.editor.draft.transfers = Number.isFinite(v) ? Math.max(1, Math.min(32, v)) : 2;
    });
    $("tgt-checkers").addEventListener("input", (e) => {
      if (!state.editor.draft) return;
      const v = parseInt(e.currentTarget.value, 10);
      state.editor.draft.checkers = Number.isFinite(v) ? Math.max(1, Math.min(64, v)) : 4;
    });

    // 云端文件管理页事件
    $("btn-files-recycle-pill").addEventListener("click", () => {
      const target = (state.config?.targets || []).find((t) => t.id === state.files.targetId);
      if (target) openTargetEditor(target);
    });
    $("files-target-select").addEventListener("change", (e) => {
      state.files.targetId = e.currentTarget.value;
      state.files.relPath = "";
      state.files.query = "";
      $("files-search").value = "";
      $("files-mkdir-bar").classList.add("hidden");
      showFilesNotice("", false);
      void loadFilesDir();
    });
    document.querySelectorAll("#files-area-tabs [data-area]").forEach((btn) => {
      btn.addEventListener("click", (e) => {
        const area = e.currentTarget.dataset.area;
        if (!area || state.files.area === area) return;
        state.files.area = area;
        state.files.relPath = "";
        state.files.query = "";
        $("files-search").value = "";
        $("files-mkdir-bar").classList.add("hidden");
        showFilesNotice("", false);
        void loadFilesDir();
      });
    });
    $("files-search").addEventListener("input", (e) => {
      state.files.query = e.currentTarget.value;
      renderFilesList();
    });
    $("btn-files-refresh").addEventListener("click", () => {
      showFilesNotice("", false);
      void loadFilesDir(true);
    });
    $("btn-files-up").addEventListener("click", () => {
      const segs = state.files.relPath ? state.files.relPath.split("/").filter(Boolean) : [];
      if (segs.length === 0) return;
      segs.pop();
      state.files.relPath = segs.join("/");
      $("files-search").value = "";
      state.files.query = "";
      void loadFilesDir();
    });
    $("files-select-all").addEventListener("change", (e) => {
      const f = state.files;
      const q = f.query.trim().toLowerCase();
      const filtered = q ? f.items.filter((i) => i.name.toLowerCase().includes(q)) : f.items;
      if (e.currentTarget.checked) {
        filtered.forEach((i) => f.selectedNames.add(i.name));
      } else {
        filtered.forEach((i) => f.selectedNames.delete(i.name));
      }
      renderFilesList();
    });
    $("btn-files-mkdir").addEventListener("click", () => {
      const bar = $("files-mkdir-bar");
      bar.classList.toggle("hidden");
      if (!bar.classList.contains("hidden")) {
        $("files-mkdir-input").value = "";
        $("files-mkdir-input").focus();
      }
    });
    $("btn-files-mkdir-cancel").addEventListener("click", () => {
      $("files-mkdir-bar").classList.add("hidden");
      $("files-mkdir-input").value = "";
    });
    $("btn-files-mkdir-confirm").addEventListener("click", () => void submitCreateStorageFolder());
    $("files-mkdir-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        void submitCreateStorageFolder();
      } else if (e.key === "Escape") {
        $("files-mkdir-bar").classList.add("hidden");
      }
    });
    $("btn-files-upload-file").addEventListener("click", async () => {
      try {
        const picked = await openDialog({
          directory: false,
          multiple: true,
          title: "选择要加密上传到独立仓库的文件",
        });
        const list = Array.isArray(picked) ? picked : typeof picked === "string" && picked ? [picked] : [];
        if (list.length > 0) void triggerStorageUpload(list);
      } catch (err) {
        showFilesNotice(String(err), true);
      }
    });
    $("btn-files-upload-dir").addEventListener("click", async () => {
      try {
        const picked = await openDialog({
          directory: true,
          multiple: false,
          title: "选择要加密上传到独立仓库的文件夹",
        });
        if (typeof picked === "string" && picked) void triggerStorageUpload([picked]);
      } catch (err) {
        showFilesNotice(String(err), true);
      }
    });
    $("btn-files-delete").addEventListener("click", () => {
      void triggerStorageDelete(getSelectedCloudItems());
    });
    $("btn-files-restore").addEventListener("click", () => {
      void triggerHistoryRestore(getSelectedCloudItems());
    });
    $("btn-files-history-delete").addEventListener("click", () => {
      void triggerHistoryDelete(getSelectedCloudItems());
    });
    $("btn-files-cancel-job").addEventListener("click", () => {
      invoke("cancel_active_job").catch(showToast);
    });
    $("btn-files-set-dl-dir").addEventListener("click", async () => {
      try {
        const picked = await openDialog({
          directory: true,
          multiple: false,
          title: "设置本机默认下载目录",
        });
        if (typeof picked === "string" && picked) {
          state.config.download_dir = picked;
          await persistConfigImmediate();
          renderFilesDownloadDestBar();
        }
      } catch (err) {
        showFilesNotice(String(err), true);
      }
    });
    $("btn-files-clear-dl-dir").addEventListener("click", async () => {
      state.config.download_dir = "";
      await persistConfigImmediate();
      renderFilesDownloadDestBar();
    });
    $("btn-files-open-dl-dir").addEventListener("click", () => {
      const dir = (state.config && state.config.download_dir) || "";
      if (dir) invoke("open_local_folder", { path: dir }).catch(showToast);
    });
    $("btn-files-download").addEventListener("click", () => {
      void triggerFilesDownload(getSelectedCloudItems(), false);
    });
    $("btn-files-download-as").addEventListener("click", () => {
      void triggerFilesDownload(getSelectedCloudItems(), true);
    });

    // 配置迁移导出 / 导入页事件
    $("btn-open-export").addEventListener("click", () => void openExportView());
    $("btn-open-import").addEventListener("click", () => void openImportView());
    $("btn-export-back").addEventListener("click", () => switchView("settings"));
    $("btn-export-cancel").addEventListener("click", () => switchView("settings"));
    $("btn-import-back").addEventListener("click", () => switchView("settings"));
    $("btn-import-cancel").addEventListener("click", () => switchView("settings"));

    for (const id of ["exp-inc-crypt", "exp-inc-local-paths", "exp-inc-prefs", "exp-inc-bisync"]) {
      $(id).addEventListener("change", renderExportView);
    }
    $("btn-exp-tgt-toggle").addEventListener("click", () => {
      const targets = (state.config && state.config.targets) || [];
      const allSelected = state.pkgExport.targetIds.size === targets.length && targets.length > 0;
      state.pkgExport.targetIds = allSelected ? new Set() : new Set(targets.map((t) => t.id));
      renderExportView();
    });
    $("btn-exp-fld-toggle").addEventListener("click", () => {
      const folders = (state.config && state.config.folders) || [];
      const allSelected = state.pkgExport.folderIds.size === folders.length && folders.length > 0;
      state.pkgExport.folderIds = allSelected ? new Set() : new Set(folders.map((f) => f.id));
      renderExportView();
    });
    $("exp-pass").addEventListener("input", updateExportPassHint);
    $("exp-pass-confirm").addEventListener("input", updateExportPassHint);
    $("btn-exp-toggle-pass").addEventListener("click", () => {
      const inp = $("exp-pass");
      inp.type = inp.type === "password" ? "text" : "password";
    });
    $("btn-exp-toggle-confirm").addEventListener("click", () => {
      const inp = $("exp-pass-confirm");
      inp.type = inp.type === "password" ? "text" : "password";
    });
    $("btn-exp-gen-pass").addEventListener("click", async () => {
      try {
        const secret = await invoke("generate_transfer_passphrase", { len: 20 });
        $("exp-pass").value = secret;
        $("exp-pass-confirm").value = secret;
        $("exp-pass").type = "text";
        $("exp-pass-confirm").type = "text";
        updateExportPassHint();
      } catch (err) {
        showToast(String(err));
      }
    });
    $("btn-exp-submit").addEventListener("click", () => void submitExport());

    $("btn-imp-pick-file").addEventListener("click", async () => {
      try {
        const picked = await openDialog({
          directory: false,
          multiple: false,
          title: "选择 RcloneFlash 加密配置包 (.rfcfg)",
          filters: [{ name: "RcloneFlash 加密配置包", extensions: ["rfcfg"] }],
        });
        if (typeof picked === "string" && picked) {
          state.pkgImport.filePath = picked;
          $("imp-file-path").value = picked;
          $("import-error").classList.add("hidden");
          $("imp-pass").focus();
        }
      } catch (err) {
        showToast(String(err));
      }
    });
    $("btn-imp-toggle-pass").addEventListener("click", () => {
      const inp = $("imp-pass");
      inp.type = inp.type === "password" ? "text" : "password";
    });
    $("imp-pass").addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        void inspectPackageFile();
      }
    });
    $("btn-imp-inspect").addEventListener("click", () => void inspectPackageFile());
    $("btn-imp-rechoose").addEventListener("click", () => {
      clearImportSessionUi();
      $("import-error").classList.add("hidden");
      $("imp-step-unlock").classList.remove("hidden");
      $("imp-unlocked-bar").classList.add("hidden");
      $("imp-step-preview").classList.add("hidden");
      $("imp-footer").classList.add("hidden");
    });

    for (const id of ["btn-imp-mode-merge", "btn-imp-mode-overwrite"]) {
      $(id).addEventListener("click", (e) => {
        const mode = e.currentTarget.dataset.impMode;
        const pi = state.pkgImport;
        if (!pi.preview || pi.mode === mode) return;
        pi.mode = mode;
        if (!pi.cryptTouched && pi.preview.crypt) {
          pi.importCrypt =
            mode === "overwrite"
              ? true
              : !(pi.preview.crypt.differs_from_current && pi.preview.crypt.current_has_targets);
        }
        if (!pi.prefsTouched && pi.preview.preferences) {
          const isFresh = pi.preview.current.target_count === 0 && pi.preview.current.folder_count === 0;
          pi.importPrefs = mode === "overwrite" || isFresh;
        }
        renderImportPreview();
      });
    }

    $("imp-inc-crypt").addEventListener("change", (e) => {
      state.pkgImport.importCrypt = e.currentTarget.checked;
      state.pkgImport.cryptTouched = true;
      renderImportPreview();
    });
    $("btn-imp-tgt-toggle").addEventListener("click", () => {
      const rows = state.pkgImport.targetRows;
      const allChecked = rows.length > 0 && rows.every((r) => r.checked);
      rows.forEach((r) => (r.checked = !allChecked));
      renderImportPreview();
    });
    $("btn-imp-fld-toggle").addEventListener("click", () => {
      const rows = state.pkgImport.folderRows;
      const allChecked = rows.length > 0 && rows.every((r) => r.checked);
      rows.forEach((r) => (r.checked = !allChecked));
      renderImportPreview();
    });
    $("imp-inc-prefs").addEventListener("change", (e) => {
      state.pkgImport.importPrefs = e.currentTarget.checked;
      state.pkgImport.prefsTouched = true;
      refreshImportValidationOnly();
    });
    $("imp-inc-bisync").addEventListener("change", (e) => {
      state.pkgImport.importBisync = e.currentTarget.checked;
      refreshImportValidationOnly();
    });
    $("imp-pause-empty").addEventListener("change", (e) => {
      state.pkgImport.pauseEmpty = e.currentTarget.checked;
    });
    $("btn-imp-apply").addEventListener("click", () => void applyImport());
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
      if (state.activeView === "import") refreshImportValidationOnly();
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
      if (state.activeView === "import") refreshImportValidationOnly();
      if (p.record) {
        const trigger = p.record.trigger || "";
        if (trigger === "仓库上传") {
          invalidateFilesCacheByTargetName(p.record.target_name, ["storage", "history"]);
        } else if (!trigger.startsWith("云端下载")) {
          // 同步/双向同步可能同时改变 sync 与 history，自动作废对应目标缓存
          invalidateFilesCacheByTargetName(p.record.target_name, ["sync", "history"]);
        }
      }
      if (p.all_done && state.activeView === "files" && p.record) {
        const ok = p.record.status === "success";
        const trigger = p.record.trigger || "";
        if (trigger === "仓库上传") {
          showFilesNotice(p.record.summary || "上传完成", !ok);
          void loadFilesDir(true);
        } else if (trigger.startsWith("云端下载")) {
          showFilesNotice(p.record.summary || "下载完成", !ok);
        } else if (state.files.area === "sync" || state.files.area === "history") {
          void loadFilesDir(true);
        }
      }
    });
    await listen("sync-idle", () => {
      state.isSyncing = false;
      state.progress = null;
      renderStatusAndProgress();
      renderBisyncBar();
      if (state.activeView === "import") refreshImportValidationOnly();
    });
    await listen("watcher-state", (ev) => {
      state.watcherState = ev.payload;
      renderStatusAndProgress();
    });

    // 窗口原生拖拽上传（仅在「文件 → 独立仓库」页生效）
    window.addEventListener("dragover", (e) => e.preventDefault());
    window.addEventListener("drop", (e) => e.preventDefault());
    const setDropHighlight = (on) => {
      const shell = $("files-list-shell");
      const overlay = $("files-drop-overlay");
      if (shell) shell.classList.toggle("drag-over", !!on);
      if (overlay) overlay.classList.toggle("hidden", !on);
    };
    await listen("tauri://drag-enter", () => {
      if (state.activeView === "files" && state.files.area === "storage") setDropHighlight(true);
    });
    await listen("tauri://drag-leave", () => setDropHighlight(false));
    await listen("tauri://drag-drop", (ev) => {
      setDropHighlight(false);
      if (state.activeView !== "files") return;
      const paths = ev.payload?.paths || [];
      if (!paths.length) return;
      if (state.files.area !== "storage") {
        showFilesNotice("当前在只读区，请切换到「独立仓库」后再拖入文件或文件夹上传。", true);
        return;
      }
      void triggerStorageUpload(paths);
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
