(function () {
  "use strict";

  const REPO = "HelloWorldGitHub114/RcloneFlash";
  const THEME_KEY = "rcloneflash-site-theme-v2";
  const REDUCED_MOTION = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  const $ = (id) => document.getElementById(id);

  /* 1. 主题与预览联动 */
  function setPreviewTheme(theme) {
    const isDark = theme === "dark";
    $("preview-img-dark")?.classList.toggle("active", isDark);
    $("preview-img-light")?.classList.toggle("active", !isDark);
    $("preview-btn-dark")?.classList.toggle("active", isDark);
    $("preview-btn-light")?.classList.toggle("active", !isDark);
    $("preview-btn-dark")?.setAttribute("aria-selected", String(isDark));
    $("preview-btn-light")?.setAttribute("aria-selected", String(!isDark));
  }

  function applyTheme(theme, persist) {
    const effective = theme === "light" ? "light" : "dark";
    document.documentElement.setAttribute("data-theme", effective);
    setPreviewTheme(effective);
    if (persist) {
      try { localStorage.setItem(THEME_KEY, effective); } catch (_) {}
    }
  }

  function initTheme() {
    let saved = null;
    try { saved = localStorage.getItem(THEME_KEY); } catch (_) {}
    applyTheme(saved || "dark", false);

    $("btn-theme")?.addEventListener("click", () => {
      const next = document.documentElement.getAttribute("data-theme") === "dark" ? "light" : "dark";
      applyTheme(next, true);
    });
    $("preview-btn-dark")?.addEventListener("click", () => setPreviewTheme("dark"));
    $("preview-btn-light")?.addEventListener("click", () => setPreviewTheme("light"));
  }

  /* 2. 首屏 Canvas 暗夜密文粒子流场 */
  function initHeroCanvas() {
    const canvas = $("hero-canvas");
    if (!canvas || REDUCED_MOTION) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    let width = 0;
    let height = 0;
    let dpr = 1;
    let rafId = 0;
    const pointer = { x: -9999, y: -9999 };
    const nodes = [];

    function resize() {
      const rect = canvas.parentElement.getBoundingClientRect();
      dpr = Math.min(window.devicePixelRatio || 1, 2);
      width = Math.max(320, Math.floor(rect.width));
      height = Math.max(420, Math.floor(rect.height));
      canvas.width = Math.floor(width * dpr);
      canvas.height = Math.floor(height * dpr);
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);

      const targetCount = Math.min(54, Math.max(24, Math.floor((width * height) / 26000)));
      nodes.length = 0;
      for (let i = 0; i < targetCount; i++) {
        nodes.push({
          x: Math.random() * width,
          y: Math.random() * height,
          vx: (Math.random() - 0.5) * 0.32,
          vy: (Math.random() - 0.5) * 0.32,
          r: 1.2 + Math.random() * 1.4,
          hue: Math.random() > 0.45 ? "124, 110, 255" : Math.random() > 0.5 ? "56, 189, 248" : "52, 211, 153",
        });
      }
    }

    canvas.parentElement.addEventListener("pointermove", (e) => {
      const rect = canvas.getBoundingClientRect();
      pointer.x = e.clientX - rect.left;
      pointer.y = e.clientY - rect.top;
    });
    canvas.parentElement.addEventListener("pointerleave", () => {
      pointer.x = -9999;
      pointer.y = -9999;
    });

    function frame() {
      rafId = requestAnimationFrame(frame);
      if (document.hidden || window.scrollY > height + 120) return;

      const isLight = document.documentElement.getAttribute("data-theme") === "light";
      ctx.clearRect(0, 0, width, height);

      for (let i = 0; i < nodes.length; i++) {
        const p = nodes[i];
        p.x += p.vx;
        p.y += p.vy;
        if (p.x < 0 || p.x > width) p.vx *= -1;
        if (p.y < 0 || p.y > height) p.vy *= -1;

        const dxm = p.x - pointer.x;
        const dym = p.y - pointer.y;
        const dm = Math.hypot(dxm, dym);
        if (dm < 140 && dm > 1) {
          p.x += (dxm / dm) * 0.55;
          p.y += (dym / dm) * 0.55;
        }

        for (let j = i + 1; j < nodes.length; j++) {
          const q = nodes[j];
          const dist = Math.hypot(p.x - q.x, p.y - q.y);
          if (dist < 135) {
            const alpha = (1 - dist / 135) * (isLight ? 0.14 : 0.22);
            ctx.strokeStyle = `rgba(${p.hue}, ${alpha.toFixed(3)})`;
            ctx.lineWidth = 1;
            ctx.beginPath();
            ctx.moveTo(p.x, p.y);
            ctx.lineTo(q.x, q.y);
            ctx.stroke();
          }
        }

        ctx.fillStyle = `rgba(${p.hue}, ${isLight ? 0.42 : 0.72})`;
        ctx.beginPath();
        ctx.arc(p.x, p.y, p.r, 0, Math.PI * 2);
        ctx.fill();
      }
    }

    resize();
    window.addEventListener("resize", resize);
    rafId = requestAnimationFrame(frame);
    window.addEventListener("beforeunload", () => cancelAnimationFrame(rafId));
  }

  /* 3. 实时明文 -> rclone crypt Base32 字符加扰动效 */
  function initCipherLab() {
    const input = $("cipher-input");
    const out = $("cipher-output");
    const presets = document.querySelectorAll(".preset-chip");
    if (!input || !out) return;

    const ALPHABET = "0123456789abcdefghjkmnpqrstvwxyz";
    let animTimer = 0;

    function deterministicCipher(text) {
      const clean = (text || "").trim();
      if (!clean) return "（输入任意文件名即时预览加密结果）";
      const segments = clean.split(/[\\/]+/).filter(Boolean);
      return segments.map((seg, idx) => {
        let h1 = (2166136261 ^ Math.imul(idx + 1, 2654435761)) >>> 0;
        let h2 = (374761393 ^ Math.imul(seg.length + 1, 2246822519)) >>> 0;
        for (let i = 0; i < seg.length; i++) {
          const ch = seg.charCodeAt(i);
          h1 = Math.imul(h1 ^ ch, 16777619) >>> 0;
          h2 = Math.imul((h2 + ch + Math.imul(i + 1, 31)) >>> 0, 2246822519) >>> 0;
        }
        const len = Math.max(20, Math.min(28, 18 + (seg.length % 10)));
        let res = "";
        let s = (h1 ^ (h2 >>> 7) ^ 0x9e3779b9) >>> 0;
        if (s === 0) s = 0x12345678;
        for (let i = 0; i < len; i++) {
          s ^= s << 13;
          s ^= s >>> 17;
          s ^= s << 5;
          s = (s + h2) >>> 0;
          res += ALPHABET[(s >>> 19) % ALPHABET.length];
        }
        return res;
      }).join("/");
    }

    function scrambleTo(target) {
      clearInterval(animTimer);
      if (REDUCED_MOTION) {
        out.textContent = target;
        return;
      }
      let step = 0;
      const total = 11;
      animTimer = setInterval(() => {
        step++;
        if (step >= total) {
          out.textContent = target;
          clearInterval(animTimer);
          return;
        }
        const locked = Math.floor((step / total) * target.length);
        let text = target.slice(0, locked);
        for (let i = locked; i < target.length; i++) {
          text += target[i] === "/" ? "/" : ALPHABET[(Math.random() * ALPHABET.length) | 0];
        }
        out.textContent = text;
      }, 28);
    }

    function updateFromInput() {
      scrambleTo(deterministicCipher(input.value));
      presets.forEach((p) => p.classList.toggle("active", p.dataset.sample === input.value.trim()));
    }

    input.addEventListener("input", updateFromInput);
    presets.forEach((btn) => {
      btn.addEventListener("click", () => {
        input.value = btn.dataset.sample || "";
        updateFromInput();
      });
    });
    out.textContent = deterministicCipher(input.value);
  }

  /* 4. 聚光灯卡片光斑 + 顶部滚动进度条 */
  function initPointerAndScrollFx() {
    const progressBar = $("scroll-progress");

    function updateScroll() {
      const maxScroll = Math.max(1, document.documentElement.scrollHeight - window.innerHeight);
      const pct = Math.min(100, Math.max(0, (window.scrollY / maxScroll) * 100));
      if (progressBar) progressBar.style.width = `${pct.toFixed(2)}%`;
    }

    window.addEventListener("scroll", updateScroll, { passive: true });
    window.addEventListener("resize", updateScroll, { passive: true });
    updateScroll();

    document.querySelectorAll(".spotlight-card").forEach((card) => {
      card.addEventListener("pointermove", (e) => {
        const r = card.getBoundingClientRect();
        card.style.setProperty("--mx", `${(e.clientX - r.left).toFixed(1)}px`);
        card.style.setProperty("--my", `${(e.clientY - r.top).toFixed(1)}px`);
        card.style.setProperty("--spot-op", "1");
      });
      card.addEventListener("pointerleave", () => {
        card.style.setProperty("--spot-op", "0");
      });
    });
  }

  /* 5. 滚动入场动效 */
  function initScrollReveals() {
    const els = document.querySelectorAll(".reveal");
    if (!("IntersectionObserver" in window) || REDUCED_MOTION) {
      els.forEach((el) => el.classList.add("in-view"));
      return;
    }

    const io = new IntersectionObserver(
      (entries) => {
        entries.forEach((entry) => {
          if (!entry.isIntersecting) return;
          entry.target.classList.add("in-view");
          io.unobserve(entry.target);
        });
      },
      { threshold: 0.04, rootMargin: "0px 0px -32px 0px" }
    );
    els.forEach((el) => io.observe(el));
  }

  /* 6. 进程生命周期三态互动演示（对应 src/lib.rs 真实逻辑） */
  function initLifecycleDemo() {
    const shell = $("rf-lifecycle");
    if (!shell) return;

    const STATES = {
      open: {
        rendererOff: false,
        gpuOff: false,
        rendererBadge: "按需运行",
        gpuBadge: "按需运行",
        rendererDesc: "借用 Windows 自带组件画界面，不用塞一整套浏览器进安装包",
        gpuDesc: "让界面滚动更顺滑，在设置里可以一键关闭进一步省内存",
        pill: "当前：打开窗口正常使用",
        isTray: false,
        title: "借用系统自带组件，单文件主程序仅 4.9 MB",
        desc: "打开窗口设置网盘或翻看云盘文件时，软件直接调用 Windows 自带的界面组件运行，不像常见桌面软件那样动辄捆绑上百 MB 的内置浏览器。",
        code: "技术参数：staticVCRuntime + WebView2LoaderStatic · 0 外挂 DLL",
      },
      lowmem: {
        rendererOff: false,
        gpuOff: true,
        rendererBadge: "省内存模式",
        gpuBadge: "已关闭加速",
        rendererDesc: "开启低内存回收策略，限制界面内存占用并缩减子进程",
        gpuDesc: "关闭独立显卡合成进程，老旧笔记本开着窗口也轻松",
        pill: "当前：网页低内存模式",
        isTray: false,
        title: "开着窗口也能关掉显卡加速，低配电脑更省内存",
        desc: "在「设置」里打开「网页低内存模式」并一键重启窗口后，会自动关掉界面显卡加速并加强内存回收，内存吃紧的轻薄本常开窗口也不卡。",
        code: "技术参数：--disable-gpu --disable-gpu-compositing --renderer-process-limit=1",
      },
      tray: {
        rendererOff: true,
        gpuOff: true,
        rendererBadge: "已关闭 · 0 进程",
        gpuBadge: "已关闭 · 0 进程",
        rendererDesc: "关闭窗口时直接销毁整个界面窗口，浏览器渲染进程彻底退出",
        gpuDesc: "随窗口关闭一并退出，后台挂机期间不吃界面内存",
        pill: "当前：缩进托盘挂机（界面进程 0 个）",
        isTray: true,
        title: "关窗直接销毁界面，后台只留原生主程序",
        desc: "开启托盘后台运行并关闭窗口后，程序会彻底销毁界面窗口而不是隐藏在后台，只保留原生主程序负责监听文件改动和定时同步，双击托盘图标时再重新拉起窗口。",
        code: "技术参数：WindowEvent::CloseRequested → destroy WebviewWindow（仅留 Rust 主进程）",
      },
    };

    const pRenderer = $("lc-proc-renderer");
    const pGpu = $("lc-proc-gpu");
    const bRenderer = $("lc-renderer-badge");
    const bGpu = $("lc-gpu-badge");
    const dRenderer = $("lc-renderer-desc");
    const dGpu = $("lc-gpu-desc");
    const pill = $("lc-state-pill");
    const title = $("lc-title");
    const desc = $("lc-desc");
    const codeWrap = $("lc-code-hint");

    function applyState(key) {
      const st = STATES[key];
      if (!st) return;
      shell.querySelectorAll(".lc-tab").forEach((btn) => {
        const active = btn.dataset.lc === key;
        btn.classList.toggle("active", active);
        btn.setAttribute("aria-selected", String(active));
      });
      pRenderer.classList.toggle("is-off", st.rendererOff);
      pGpu.classList.toggle("is-off", st.gpuOff);
      bRenderer.textContent = st.rendererBadge;
      bRenderer.className = `lc-badge ${st.rendererOff ? "off" : "accent"}`;
      bGpu.textContent = st.gpuBadge;
      bGpu.className = `lc-badge ${st.gpuOff ? "off" : "accent"}`;
      dRenderer.textContent = st.rendererDesc;
      dGpu.textContent = st.gpuDesc;
      pill.textContent = st.pill;
      pill.classList.toggle("tray", st.isTray);
      title.textContent = st.title;
      desc.textContent = st.desc;
      codeWrap.innerHTML = `<code>${st.code}</code>`;
    }

    shell.querySelectorAll(".lc-tab").forEach((btn) => {
      btn.addEventListener("click", () => applyState(btn.dataset.lc));
    });
  }

  /* 7. Bento 互动微组件：路由流光、防抖倒计时、便携舱、同步模式 */
  function initBentoWidgets() {
    // 7.1 多文件夹路由高亮
    const viz = $("route-viz");
    if (viz) {
      viz.dataset.filter = "all";
      viz.querySelectorAll(".route-chip").forEach((chip) => {
        chip.addEventListener("click", () => {
          viz.querySelectorAll(".route-chip").forEach((c) => c.classList.toggle("active", c === chip));
          viz.dataset.filter = chip.dataset.route;
          $("rt-dav-path").textContent = chip.dataset.route === "app" ? "sync/软件数据/（只传到这个网盘）" : "sync/笔记/ · sync/软件数据/";
          $("rt-s3-path").textContent = chip.dataset.route === "app" ? "（不传这个文件夹）" : "sync/笔记/";
        });
      });
    }

    // 7.2 实时防抖倒计时体验
    const ring = $("debounce-ring");
    const numEl = $("debounce-num");
    const statusEl = $("debounce-status");
    const subEl = $("debounce-sub");
    if (ring && numEl) {
      const CIRC = 226.2;
      let sec = 18;
      let syncedPause = 0;

      function renderDebounce() {
        if (syncedPause > 0) {
          ring.classList.add("synced");
          ring.style.strokeDashoffset = "0";
          numEl.textContent = "完成";
          return;
        }
        ring.classList.remove("synced");
        const offset = CIRC * (1 - sec / 20);
        ring.style.strokeDashoffset = offset.toFixed(1);
        numEl.textContent = `${sec}s`;
      }

      function triggerSyncDone() {
        syncedPause = 4;
        statusEl.innerHTML = "已自动同步 <strong>论文与笔记</strong>";
        subEl.textContent = "只上传刚改过的文件 · 耗时 0.4 秒";
        renderDebounce();
      }

      function resetCountdown(label) {
        syncedPause = 0;
        sec = 20;
        statusEl.innerHTML = `检测到 <strong>${label}</strong> 刚保存`;
        subEl.textContent = "等停手几秒再合并上传，只同步「论文与笔记」";
        renderDebounce();
      }

      $("btn-sim-skip")?.addEventListener("click", triggerSyncDone);
      $("btn-sim-edit")?.addEventListener("click", () => resetCountdown("毕业论文.docx（重新计时）"));

      renderDebounce();
      setInterval(() => {
        if (document.hidden) return;
        if (syncedPause > 0) {
          syncedPause--;
          if (syncedPause === 0) resetCountdown("毕业论文.docx");
          return;
        }
        sec--;
        if (sec <= 0) triggerSyncDone();
        else renderDebounce();
      }, 1000);
    }

    // 7.3 绿色免安装目录节点解释
    const CAP_TEXT = {
      vault: "账号和加密密码都用当前 Windows 账户加密锁在 config.vault（DPAPI）里，本机随便换盘挪动文件夹都能照常打开，别人拷去其他电脑却解不开；换新电脑时可在设置页导出带口令的 .rfcfg 迁移包一键搬家。",
      bisync: "记录两台电脑上次双向同步的对照状态，精准分辨哪边新增、改了或删了什么，避免误覆盖。",
      webview: "把软件界面产生的缓存全都锁在程序旁边的目录里，不往系统 C 盘乱写零散文件，删掉目录就干干净净。",
      cloud: "网盘里分成 sync/（自动同步）、storage/（手动独立加密云盘）和 history/（回收站）三个独立目录，互不干扰。",
    };
    document.querySelectorAll(".cap-node").forEach((btn) => {
      btn.addEventListener("click", () => {
        document.querySelectorAll(".cap-node").forEach((n) => n.classList.toggle("active", n === btn));
        $("cap-explain").textContent = CAP_TEXT[btn.dataset.cap] || "";
      });
    });

    // 7.4 四种备份方式模拟器
    const MODES = {
      archive: {
        arrow: "→",
        files: '<div class="file-chip add">+ 新增方案.md</div><div class="file-chip mod">✓ 更新为最新版数据.xlsx</div><div class="file-chip gone">− 从同步区移出草稿.txt</div>',
        hist: '<div class="file-chip hist">↳ 保留旧版数据.xlsx</div><div class="file-chip hist">↳ 保留已删草稿.txt</div>',
        note: "最推荐的日常模式：同步区保持清爽，改坏或误删的旧文件会自动进回收站，在「云盘 → 回收站」可以一键放回原位，也能设置保留几个版本或保留多少天。",
      },
      mirror: {
        arrow: "→",
        files: '<div class="file-chip add">+ 新增方案.md</div><div class="file-chip mod">✓ 覆盖为最新版数据.xlsx</div><div class="file-chip gone">× 同步删除草稿.txt</div>',
        hist: '<div class="file-chip empty">不留旧版 · 最省网盘空间</div>',
        note: "网盘和电脑保持完全一模一样，不额外存历史版本，适合空间比较紧张的网盘或第二份镜像副本。",
      },
      copy: {
        arrow: "→",
        files: '<div class="file-chip add">+ 新增方案.md</div><div class="file-chip mod">✓ 更新为最新版数据.xlsx</div><div class="file-chip add">✓ 网盘继续保留草稿.txt</div>',
        hist: '<div class="file-chip empty">只传不删 · 永不主动删除</div>',
        note: "就算电脑上手滑把文件删了，网盘或移动硬盘里也照样留着，非常适合长期冷备份存档。",
      },
      bisync: {
        arrow: "⇄",
        files: '<div class="file-chip add">⇄ 两边新增和修改自动合并</div><div class="file-chip mod">⇄ 同时改了同一份就两份都留</div><div class="file-chip gone">⇄ 哪边删了另一边也跟着删</div>',
        hist: '<div class="file-chip hist">↳ 被替换的旧版也进回收站</div>',
        note: "家里电脑和公司电脑两边都能改、自动合并同步，不用怕覆盖丢内容，还能顺手把最新结果再备一份到其他网盘。",
      },
      pull: {
        arrow: "←",
        files: '<div class="file-chip add">↓ 从云端拉取新增与更新文件</div><div class="file-chip mod">✓ 本地独有文件默认保留</div><div class="file-chip empty">不反向修改云端任何文件</div>',
        hist: '<div class="file-chip empty">仅单源拉取 · 可选严格镜像</div>',
        note: "适合把共享资料或另一台电脑传好的素材单向同步回本机：默认只增改不删本地文件，需要严格与云端一致时也可手动勾选同步删除本地多余文件。",
      },
    };
    document.querySelectorAll(".mode-pill").forEach((pill) => {
      pill.addEventListener("click", () => {
        const data = MODES[pill.dataset.mode];
        if (!data) return;
        document.querySelectorAll(".mode-pill").forEach((p) => p.classList.toggle("active", p === pill));
        $("mode-arrow").textContent = data.arrow;
        $("mode-files-out").innerHTML = data.files;
        $("mode-hist-out").innerHTML = data.hist;
        $("mode-note").textContent = data.note;
      });
    });

    // 7.5 4层安全护盾联动
    document.querySelectorAll(".layer-item").forEach((item) => {
      const activate = () => {
        const lv = item.dataset.layer;
        document.querySelectorAll(".layer-item").forEach((i) => i.classList.toggle("active", i === item));
        document.querySelectorAll(".s-ring").forEach((ringEl) => {
          ringEl.classList.toggle("active", ringEl.classList.contains(`r${lv}`));
        });
      };
      item.addEventListener("click", activate);
      item.addEventListener("mouseenter", activate);
    });
  }

  /* 8. 复制构建命令 */
  function initCopyCmd() {
    const btn = $("btn-copy-cmd");
    const code = $("build-cmd");
    if (!btn || !code) return;
    btn.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(code.textContent.trim());
        btn.textContent = "已复制";
        setTimeout(() => { btn.textContent = "复制"; }, 1800);
      } catch (_) {
        btn.textContent = "手动复制";
      }
    });
  }

  /* 9. 在线自动对接最新 GitHub Release */
  async function refreshLatestRelease() {
    if (window.location.protocol === "file:") return;
    const ctrl = typeof AbortController !== "undefined" ? new AbortController() : null;
    const timer = ctrl ? setTimeout(() => ctrl.abort(), 4000) : null;
    try {
      const res = await fetch(`https://api.github.com/repos/${REPO}/releases/latest`, {
        headers: { Accept: "application/vnd.github+json" },
        signal: ctrl ? ctrl.signal : undefined,
      });
      if (!res.ok) return;
      const data = await res.json();
      if (!data?.tag_name) return;

      const ver = $("nav-version");
      if (ver) ver.textContent = data.tag_name;
      const rel = $("release-link");
      if (rel && data.html_url) rel.href = data.html_url;
      const relBottom = $("release-link-bottom");
      if (relBottom && data.html_url) relBottom.href = data.html_url;

      const assets = Array.isArray(data.assets) ? data.assets : [];
      const portable = assets.find((a) => /portable\.zip$/i.test(a.name));
      const pure = assets.find((a) => /pure\.zip$/i.test(a.name));
      const fmtMB = (b) => `${(b / (1024 * 1024)).toFixed(1)} MB`;

      if (portable?.browser_download_url) {
        $("dl-portable").href = portable.browser_download_url;
        $("dl-portable-bottom").href = portable.browser_download_url;
        if (portable.size) {
          const text = `含 rclone · 推荐 · ${fmtMB(portable.size)}`;
          $("dl-portable-meta").textContent = text;
          $("dl-portable-bottom-meta").textContent = text;
        }
      }
      if (pure?.browser_download_url) {
        $("dl-pure").href = pure.browser_download_url;
        $("dl-pure-bottom").href = pure.browser_download_url;
        if (pure.size) {
          const text = `已有 rclone 可选 · ${fmtMB(pure.size)}`;
          $("dl-pure-meta").textContent = text;
          $("dl-pure-bottom-meta").textContent = text;
        }
      }
    } catch (_) {
      // 离线打开或限流时保留内置默认链接。
    } finally {
      if (timer) clearTimeout(timer);
    }
  }

  document.addEventListener("DOMContentLoaded", () => {
    initTheme();
    initHeroCanvas();
    initCipherLab();
    initPointerAndScrollFx();
    initScrollReveals();
    initLifecycleDemo();
    initBentoWidgets();
    initCopyCmd();
    void refreshLatestRelease();
  });
})();
