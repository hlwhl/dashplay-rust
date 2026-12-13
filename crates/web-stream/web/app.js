(() => {
  const canvas = document.getElementById("carplay-canvas");
  const ctx = canvas.getContext("2d", { alpha: false, desynchronized: true }) || canvas.getContext("2d");
  const hud = document.getElementById("hud");
  const statusPill = document.getElementById("status-pill");
  const overlay = document.getElementById("overlay");
  const overlayMsg = document.getElementById("overlay-msg");
  const overlayMeta = document.getElementById("overlay-meta");
  const caveatEl = document.getElementById("fullscreen-caveat");
  const btnFullscreen = document.getElementById("btn-fullscreen");
  const btnBt = document.getElementById("btn-bt");
  const btnOpenSettings = document.getElementById("btn-open-settings");
  const idleHint = document.getElementById("idle-hint");
  const btnScan = document.getElementById("btn-scan");
  const btnAutoReconnect = document.getElementById("btn-auto-reconnect");
  const btnNight = document.getElementById("btn-night");
  const btnDecode = document.getElementById("btn-decode");
  const btnVideoAllow = document.getElementById("btn-video-allow");
  const dpiButtons = Array.from(document.querySelectorAll(".dpi-btn"));
  const prefsNote = document.getElementById("prefs-note");
  const videoLayer = document.getElementById("video-layer");
  const videoEl = document.getElementById("carplay-video");
  const videoTitle = document.getElementById("video-title");
  const videoNotice = document.getElementById("video-notice");
  const btnCloseVideo = document.getElementById("btn-close-video");
  const btInfo = document.getElementById("bt-info");
  const btList = document.getElementById("bt-list");
  const tlsStatus = document.getElementById("tls-status");
  const tlsLinkWrap = document.getElementById("tls-link-wrap");
  const duckSubInput = document.getElementById("duck-sub");
  const duckTokenInput = document.getElementById("duck-token");
  const btnDuckIssue = document.getElementById("btn-duck-issue");

  let ws = null;
  let decoder = null;
  let awaitingKeyFrame = true;
  let fullscreenStrategy = null;
  // "auto" | "dark" | "light"
  let nightPref = localStorage.getItem("dashplay_night_pref") || "auto";
  // "auto" | "software" | "hardware" (auto falls back to software decode if Tesla D-gear pauses HW decoder)
  let decodePref = localStorage.getItem("dashplay_decode_pref") || "auto";
  let runtimeForceSoftware = false;
  let lastCodecArgs = null; // { isH265, desc }
  let lastWsRxMs = Date.now();
  let lastDecodeFeedMs = 0;
  let lastFrameOutMs = 0;
  let framesFedSinceOut = 0;
  const darkMediaQuery = window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)") : null;
  let autoReconnectEnabled = true;
  let currentWidthMm = 240;
  let videoAllowed = true;
  let activeVideoUuid = "";
  let activeHls = null;
  let lastVideoReportMs = 0;
  let hlsLoadPromise = null;
  let scanning = false;
  let hasVideoFrame = false;
  let lastConfigKey = null;
  let lastKeyframeAskMs = 0;
  let hudHideTimer = null;
  let fpsFrameCount = 0;
  let fpsWindowStart = performance.now();
  let currentFps = 0;
  let lastStatusW = 0;
  let lastStatusH = 0;
  let lastStatusAccel = "";
  let pendingFrame = null;
  let rafScheduled = false;
  let recentDecodeErrors = 0;
  let lastDecodeErrorMs = 0;

  function renderPendingFrame() {
    rafScheduled = false;
    const frame = pendingFrame;
    pendingFrame = null;
    if (!frame) return;
    try {
      if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
        canvas.width = frame.displayWidth;
        canvas.height = frame.displayHeight;
      }
      ctx.drawImage(frame, 0, 0, canvas.width, canvas.height);
    } finally {
      frame.close();
    }
  }

  function updateStatusPill(w, h, accel) {
    const fpsSuffix = currentFps > 0 ? ` · ${currentFps}fps` : "";
    const decTag = accel === "prefer-software" ? " · SW" : "";
    statusPill.textContent = `CarPlay 运行中 (${w}×${h}${fpsSuffix}${decTag})`;
    lastStatusW = w;
    lastStatusH = h;
    lastStatusAccel = accel;
  }

  const isTeslaBrowser = /Tesla/i.test(navigator.userAgent || "");

  function clearHudTimer() {
    if (hudHideTimer) {
      clearTimeout(hudHideTimer);
      hudHideTimer = null;
    }
  }

  function showHud() {
    hud.classList.remove("hud-hidden");
  }

  function hideHud() {
    clearHudTimer();
    hud.classList.add("hud-hidden");
  }

  function scheduleHudAutoHide(delayMs = 2000) {
    clearHudTimer();
    showHud();
    hudHideTimer = setTimeout(() => {
      hudHideTimer = null;
      if (hasVideoFrame && overlay.classList.contains("hidden")) {
        hud.classList.add("hud-hidden");
      }
    }, delayMs);
  }

  function setOverlayVisible(visible) {
    if (visible) {
      clearHudTimer();
      showHud();
      overlay.classList.remove("hidden");
      btnBt.textContent = hasVideoFrame ? "返回画面" : "收起设置";
      refreshStatus();
      refreshBluetooth();
      refreshTls();
      refreshPrefs();
    } else {
      overlay.classList.add("hidden");
      btnBt.textContent = "设置 / 证书";
      if (hasVideoFrame) {
        if (window.__userClosedSettings) {
          window.__userClosedSettings = false;
          hideHud();
        } else {
          scheduleHudAutoHide(2000);
        }
      }
    }
  }

  function isAlreadyBorderless() {
    if (!window.screen || !window.screen.width) return false;
    const dpr = window.devicePixelRatio || 1;
    return (window.innerWidth * dpr) / (window.screen.width * dpr) >= 0.94;
  }

  function sendJson(obj) {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(obj));
    }
  }

  function reportViewport() {
    const dpr = window.devicePixelRatio || 1;
    // Never overwrite canvas.width/height here when video is already painted — setting
    // canvas.width clears the canvas to blank black, breaking last-frame hold across resize!
    if (!hasVideoFrame) {
      canvas.width = Math.max(640, Math.round(window.innerWidth * dpr));
      canvas.height = Math.max(360, Math.round(window.innerHeight * dpr));
    }
    sendJson({
      type: "viewport",
      css_width: window.innerWidth,
      css_height: window.innerHeight,
      device_pixel_ratio: dpr,
      screen_width: window.screen ? window.screen.width : window.innerWidth,
      screen_height: window.screen ? window.screen.height : window.innerHeight,
    });
    updateFullscreenButton();
  }

  function updateFullscreenButton() {
    if (!isTeslaBrowser) {
      if (document.fullscreenEnabled) {
        btnFullscreen.textContent = document.fullscreenElement ? "退出全屏" : "网页全屏";
        btnFullscreen.classList.remove("hidden");
      } else {
        btnFullscreen.classList.add("hidden");
      }
      return;
    }
    if (!fullscreenStrategy || fullscreenStrategy.mode === "disabled") {
      btnFullscreen.classList.add("hidden");
      return;
    }
    btnFullscreen.textContent = "特斯拉全屏";
    if (isAlreadyBorderless()) {
      btnFullscreen.classList.add("hidden");
    } else {
      btnFullscreen.classList.remove("hidden");
    }
  }

  function avcCodecFromDescription(desc) {
    if (desc && desc.byteLength >= 4) {
      const h = (b) => b.toString(16).padStart(2, "0");
      return `avc1.${h(desc[1])}${h(desc[2])}${h(desc[3])}`;
    }
    return "avc1.640028";
  }

  function bytesKey(isH265, bytes) {
    if (!bytes) return `${isH265 ? 1 : 0}:none`;
    let s = `${isH265 ? 1 : 0}:`;
    for (let i = 0; i < bytes.length; i++) s += bytes[i].toString(16).padStart(2, "0");
    return s;
  }

  function requestKeyframeThrottled() {
    const now = Date.now();
    if (now - lastKeyframeAskMs < 1500) return;
    lastKeyframeAskMs = now;
    sendJson({ type: "request_keyframe" });
  }

  function currentHardwareAccel() {
    if (decodePref === "software" || (decodePref === "auto" && runtimeForceSoftware)) {
      return "prefer-software";
    }
    if (decodePref === "hardware") {
      return "prefer-hardware";
    }
    return "no-preference";
  }

  function updateDecodeButton() {
    if (!btnDecode) return;
    if (decodePref === "software") {
      btnDecode.textContent = "解码: 软解(D挡)";
    } else if (decodePref === "hardware") {
      btnDecode.textContent = "解码: 硬解";
    } else {
      btnDecode.textContent = runtimeForceSoftware ? "解码: 自动(已切软解)" : "解码: 自动";
    }
  }

  function configureDecoder(isH265, descriptionBytes, forceReinit = false) {
    if (!("VideoDecoder" in window)) {
      overlayMsg.textContent = "当前页面不是安全上下文（请使用 HTTPS 域名或 :18443 端口访问以启用 WebCodecs）";
      return null;
    }
    if (descriptionBytes && descriptionBytes.byteLength > 0) {
      lastCodecArgs = { isH265, desc: new Uint8Array(descriptionBytes) };
    }
    const accel = currentHardwareAccel();
    const key = `${bytesKey(isH265, descriptionBytes)}:${accel}`;
    // CRITICAL: iPhone repeats identical VideoConfig with every IDR keyframe!
    // Never tear down a running decoder when config is unchanged.
    if (!forceReinit && decoder && decoder.state === "configured" && lastConfigKey === key) {
      return decoder;
    }
    if (decoder) {
      try { decoder.close(); } catch (_) {}
      decoder = null;
    }
    const codec = isH265 ? "hev1.1.6.L93.B0" : avcCodecFromDescription(descriptionBytes);
    decoder = new VideoDecoder({
      output(frame) {
        const isFirstFrame = !hasVideoFrame;
        hasVideoFrame = true;
        lastFrameOutMs = Date.now();
        framesFedSinceOut = 0;
        if (isFirstFrame) {
          idleHint.classList.add("hidden");
          overlayMsg.textContent = "CarPlay 已连接运行中";
          applyNightMode();
          if (!overlay.classList.contains("hidden") && !window.__userOpenedSettings) {
            setOverlayVisible(false);
          } else if (overlay.classList.contains("hidden")) {
            scheduleHudAutoHide(2000);
          }
        }
        fpsFrameCount++;
        const now = performance.now();
        let shouldRefreshPill =
          isFirstFrame ||
          frame.displayWidth !== lastStatusW ||
          frame.displayHeight !== lastStatusH ||
          accel !== lastStatusAccel;
        if (now - fpsWindowStart >= 1000) {
          currentFps = Math.round((fpsFrameCount * 1000) / (now - fpsWindowStart));
          fpsFrameCount = 0;
          fpsWindowStart = now;
          shouldRefreshPill = true;
        }
        if (shouldRefreshPill) {
          updateStatusPill(frame.displayWidth, frame.displayHeight, accel);
        }
        // Coalesce onto VSync: always keep only the newest decoded VideoFrame and release superseded ones.
        if (pendingFrame) {
          try { pendingFrame.close(); } catch (_) {}
        }
        pendingFrame = frame;
        if (!rafScheduled) {
          rafScheduled = true;
          requestAnimationFrame(renderPendingFrame);
        }
      },
      error(err) {
        console.error("WebCodecs error:", err);
        overlayMsg.textContent = `视频解码错误: ${err && err.message ? err.message : err}`;
        awaitingKeyFrame = true;
        lastConfigKey = null;
        try { decoder.close(); } catch (_) {}
        decoder = null;
        const now = Date.now();
        if (now - lastDecodeErrorMs < 10000) {
          recentDecodeErrors++;
        } else {
          recentDecodeErrors = 1;
        }
        lastDecodeErrorMs = now;
        // Only auto-switch to CPU software decode on Tesla browser or repeated decode failures
        if (decodePref === "auto" && !runtimeForceSoftware && (isTeslaBrowser || recentDecodeErrors >= 3)) {
          runtimeForceSoftware = true;
          updateDecodeButton();
        }
        requestKeyframeThrottled();
      },
    });
    const cfg = { codec, optimizeForLatency: true, hardwareAcceleration: accel };
    if (descriptionBytes && descriptionBytes.byteLength > 0) {
      cfg.description = descriptionBytes;
    }
    decoder.configure(cfg);
    lastConfigKey = key;
    awaitingKeyFrame = true;
    framesFedSinceOut = 0;
    lastFrameOutMs = Date.now();
    updateDecodeButton();
    return decoder;
  }

  function handleVideoBinary(buffer) {
    if (buffer.byteLength < 2) return;
    const view = new DataView(buffer);
    const flags = view.getUint8(0);
    const isConfig = (flags & 0x80) !== 0;
    const isH265 = (flags & 0x02) !== 0;

    if (isConfig) {
      const desc = new Uint8Array(buffer, 1);
      configureDecoder(isH265, desc);
      return;
    }

    if (buffer.byteLength <= 9) return;
    const isKey = (flags & 0x01) !== 0;
    const timestamp = Number(view.getBigUint64(1, true));
    const payload = new Uint8Array(buffer, 9);

    if (awaitingKeyFrame && !isKey) return;
    if (!decoder || decoder.state !== "configured") {
      configureDecoder(isH265, lastCodecArgs ? lastCodecArgs.desc : null);
    }
    if (!decoder) return;

    // NEVER drop individual mid-GOP H.264 delta frames (that corrupts every following P-frame!).
    // Only reset cleanly and request a fresh IDR keyframe if the decoder queue is severely backed up (>20 frames).
    if (decoder.decodeQueueSize >= 20) {
      console.warn("VideoDecoder queue severely backed up; resetting and requesting IDR");
      awaitingKeyFrame = true;
      lastConfigKey = null;
      configureDecoder(isH265, lastCodecArgs ? lastCodecArgs.desc : null, true);
      requestKeyframeThrottled();
      if (!isKey) return;
    }

    awaitingKeyFrame = false;
    lastDecodeFeedMs = Date.now();
    framesFedSinceOut++;

    try {
      decoder.decode(
        new EncodedVideoChunk({
          type: isKey ? "key" : "delta",
          timestamp,
          data: payload,
        })
      );
    } catch (e) {
      console.warn("decoder.decode threw:", e);
      awaitingKeyFrame = true;
      lastConfigKey = null;
      requestKeyframeThrottled();
    }
  }

  function connectWs() {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    ws = new WebSocket(`${proto}//${location.host}/ws`);
    ws.binaryType = "arraybuffer";

    ws.onopen = () => {
      lastWsRxMs = Date.now();
      statusPill.textContent = "盒子已连接 · 等待 CarPlay 画面";
      awaitingKeyFrame = true;
      reportViewport();
      applyNightMode();
    };

    ws.onmessage = (ev) => {
      lastWsRxMs = Date.now();
      if (typeof ev.data === "string") {
        const msg = JSON.parse(ev.data);
        if (msg.type === "hello") {
          fullscreenStrategy = msg.fullscreen;
          updateFullscreenButton();
          if (fullscreenStrategy && fullscreenStrategy.caveat_note) {
            caveatEl.textContent = fullscreenStrategy.caveat_note;
            caveatEl.classList.remove("hidden");
          }
        } else if (msg.type === "video_playback") {
          handleVideoPlaybackCommand(msg);
        }
      } else if (ev.data instanceof ArrayBuffer) {
        handleVideoBinary(ev.data);
      }
    };

    ws.onclose = () => {
      hasVideoFrame = false;
      clearHudTimer();
      showHud();
      statusPill.textContent = "连接已断开，正在重连...";
      setTimeout(connectWs, 1500);
    };
  }

  async function refreshStatus() {
    try {
      const res = await fetch("/status.json", { cache: "no-store" });
      const s = await res.json();
      const mfiText = s.mfi_ready ? "MFi 就绪" : "缺少 MFi 认证文件 (identity.pk8 / certificate.p7b)";
      const tempText = s.thermal && s.thermal.temp_c != null ? `${s.thermal.temp_c.toFixed(1)}°C` : "N/A";
      overlayMeta.textContent =
        `v${s.version} | profile=${s.vehicle_profile} | board=${s.board_id} | ${mfiText} | state=${s.session_state} | CPU=${tempText}`;
    } catch (_) {
      overlayMeta.textContent = "无法读取 /status.json";
    }
  }

  async function refreshTls() {
    try {
      const res = await fetch("/api/tls/status", { cache: "no-store" });
      const data = await res.json();
      if (data.configured_subdomain && !duckSubInput.value) {
        duckSubInput.value = data.configured_subdomain;
      }
      const st = data.cert_status || { state: "self_signed" };
      if (st.state === "self_signed") {
        tlsStatus.textContent = `当前使用自签证书 | 特斯拉无侵入副 IP: ${data.tesla_vip}:443`;
        tlsLinkWrap.textContent = "";
      } else if (st.state === "issuing") {
        tlsStatus.textContent = `正在申请 ${st.domain}: ${st.step}`;
        btnDuckIssue.disabled = true;
      } else if (st.state === "issued") {
        const dt = new Date((st.issued_at_epoch || 0) * 1000).toLocaleString();
        tlsStatus.textContent = `Let's Encrypt 正式证书已生效 (${st.domain}, 签发于 ${dt}) -> 本地解析至 ${data.tesla_vip}:443`;
        tlsLinkWrap.innerHTML = `特斯拉访问地址：<a href="https://${st.domain}/" target="_blank">https://${st.domain}/</a>`;
        btnDuckIssue.disabled = false;
      } else if (st.state === "failed") {
        tlsStatus.textContent = `证书申请失败 (${st.domain}): ${st.reason}`;
        btnDuckIssue.disabled = false;
      }
    } catch (_) {
      tlsStatus.textContent = "无法读取证书状态";
    }
  }

  async function refreshBluetooth() {
    try {
      const res = await fetch("/api/bluetooth/status", { cache: "no-store" });
      const bt = await res.json();
      if (!bt.available) {
        btInfo.textContent = `蓝牙未就绪：${bt.error || "offline"}`;
        btList.innerHTML = "";
        return;
      }
      btInfo.textContent = `适配器 ${bt.address || "-"} | Powered=${bt.powered} | 扫描中=${bt.discovering}`;
      btList.innerHTML = "";
      const devs = bt.devices || [];
      if (devs.length === 0) {
        const empty = document.createElement("div");
        empty.className = "meta";
        empty.textContent = bt.discovering
          ? "正在搜索附近经典蓝牙设备… 请确认 iPhone 正停留在「设置 → 蓝牙」页面。"
          : "暂无已配对或发现的设备。请打开 iPhone「设置 → 蓝牙」后点击上方「扫描附近 iPhone」，或在 iPhone 上直接点 DashPlay-Rust。";
        btList.appendChild(empty);
      }
      for (const dev of devs) {
        const row = document.createElement("div");
        row.className = "bt-row";
        const infoBox = document.createElement("div");
        const nameEl = document.createElement("div");
        nameEl.className = "bt-name";
        nameEl.textContent = `${dev.name}${dev.paired ? " · 已配对" : ""}`;
        const macEl = document.createElement("div");
        macEl.className = "bt-mac";
        macEl.textContent = dev.address;
        infoBox.appendChild(nameEl);
        infoBox.appendChild(macEl);

        const act = document.createElement("button");
        act.type = "button";
        act.className = "btn small";
        act.textContent = dev.paired ? "连接 CarPlay" : "配对";
        act.onclick = async () => {
          act.disabled = true;
          act.textContent = dev.paired ? "正在邀请..." : "请在 iPhone 确认...";
          const endpoint = dev.paired ? "/api/bluetooth/invite" : "/api/bluetooth/pair";
          await fetch(endpoint, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ address: dev.address }),
          });
          setTimeout(() => { act.disabled = false; refreshBluetooth(); }, 2000);
        };
        row.appendChild(infoBox);
        row.appendChild(act);
        btList.appendChild(row);
      }
    } catch (_) {
      btInfo.textContent = "蓝牙状态读取失败";
    }
  }

  btnDuckIssue.addEventListener("click", async () => {
    const subdomain = duckSubInput.value.trim();
    const token = duckTokenInput.value.trim();
    if (!subdomain || !token) {
      tlsStatus.textContent = "请填写 DuckDNS 子域名和 Token";
      return;
    }
    btnDuckIssue.disabled = true;
    tlsStatus.textContent = "正在提交申请...";
    try {
      const res = await fetch("/api/tls/duckdns", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ subdomain, token, staging: false }),
      });
      const r = await res.json();
      tlsStatus.textContent = r.message;
      if (!r.ok) btnDuckIssue.disabled = false;
    } catch (e) {
      tlsStatus.textContent = `请求失败: ${e}`;
      btnDuckIssue.disabled = false;
    }
  });

  btnFullscreen.addEventListener("click", async () => {
    if (!isTeslaBrowser) {
      if (document.fullscreenElement) {
        document.exitFullscreen().catch(() => {});
      } else if (document.documentElement.requestFullscreen) {
        document.documentElement.requestFullscreen().catch(() => {});
      }
      return;
    }
    if (!fullscreenStrategy) return;
    if (fullscreenStrategy.mode === "native_api") {
      if (document.documentElement.requestFullscreen) {
        document.documentElement.requestFullscreen().catch(() => {});
      }
      return;
    }
    if (fullscreenStrategy.mode === "redirect_chain") {
      btnFullscreen.disabled = true;
      btnFullscreen.textContent = "正在跳转全屏...";
      sendJson({ type: "fullscreen_intent" });
      try {
        const target = encodeURIComponent(window.location.href);
        const res = await fetch(`/api/fullscreen-url?current_url=${target}`, { cache: "no-store" });
        const data = await res.json();
        if (data.redirect_url) {
          window.location.href = data.redirect_url;
          return;
        }
      } catch (e) {
        console.error("Fullscreen redirect lookup failed:", e);
      }
      btnFullscreen.disabled = false;
      btnFullscreen.textContent = "特斯拉全屏";
    }
  });

  document.addEventListener("fullscreenchange", updateFullscreenButton);

  btnBt.addEventListener("click", () => {
    const willOpen = overlay.classList.contains("hidden");
    window.__userOpenedSettings = willOpen;
    if (!willOpen) window.__userClosedSettings = true;
    setOverlayVisible(willOpen);
  });

  btnOpenSettings.addEventListener("click", () => {
    window.__userOpenedSettings = true;
    setOverlayVisible(true);
  });

  btnScan.addEventListener("click", async () => {
    scanning = !scanning;
    btnScan.textContent = scanning ? "停止扫描" : "扫描附近 iPhone";
    await fetch("/api/bluetooth/scan", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ enable: scanning }),
    });
    refreshBluetooth();
  });

  function resolveNightMode() {
    if (nightPref === "dark") return true;
    if (nightPref === "light") return false;
    return !!(darkMediaQuery && darkMediaQuery.matches);
  }

  function updateNightButton() {
    if (nightPref === "auto") {
      const darkNow = resolveNightMode();
      btnNight.textContent = `日/夜: 自动(${darkNow ? "夜" : "日"})`;
    } else if (nightPref === "dark") {
      btnNight.textContent = "日/夜: 夜间";
    } else {
      btnNight.textContent = "日/夜: 日间";
    }
  }

  function applyNightMode() {
    updateNightButton();
    sendJson({ type: "night_mode", night: resolveNightMode() });
  }

  if (darkMediaQuery) {
    const onSchemeChange = () => {
      if (nightPref === "auto") applyNightMode();
    };
    if (darkMediaQuery.addEventListener) {
      darkMediaQuery.addEventListener("change", onSchemeChange);
    } else if (darkMediaQuery.addListener) {
      darkMediaQuery.addListener(onSchemeChange);
    }
  }

  btnNight.addEventListener("click", () => {
    nightPref = nightPref === "auto" ? "dark" : (nightPref === "dark" ? "light" : "auto");
    try { localStorage.setItem("dashplay_night_pref", nightPref); } catch (_) {}
    applyNightMode();
  });

  if (btnDecode) {
    btnDecode.addEventListener("click", () => {
      decodePref = decodePref === "auto" ? "software" : (decodePref === "software" ? "hardware" : "auto");
      runtimeForceSoftware = false;
      try { localStorage.setItem("dashplay_decode_pref", decodePref); } catch (_) {}
      updateDecodeButton();
      if (lastCodecArgs) {
        configureDecoder(lastCodecArgs.isH265, lastCodecArgs.desc, true);
        requestKeyframeThrottled();
      }
      prefsNote.textContent = decodePref === "software"
        ? "已切换软解（prefer-software），可防止特斯拉 D 挡硬件解码被暂停"
        : (decodePref === "hardware" ? "已切换硬件解码" : "已切换自动解码（D 挡卡住 2.5 秒自动切软解）");
    });
  }

  function renderPrefsUi() {
    btnAutoReconnect.textContent = autoReconnectEnabled ? "自动重连: 开" : "自动重连: 关";
    btnAutoReconnect.classList.toggle("active", autoReconnectEnabled);
    for (const b of dpiButtons) {
      const mm = Number(b.dataset.mm);
      b.classList.toggle("active", Math.abs(mm - currentWidthMm) <= 20);
    }
  }

  async function refreshPrefs() {
    try {
      const res = await fetch("/api/prefs", { cache: "no-store" });
      const p = await res.json();
      autoReconnectEnabled = !!p.auto_reconnect;
      currentWidthMm = Number(p.width_physical_mm || 240);
      renderPrefsUi();
    } catch (_) {}
  }

  async function savePrefs(patch, noteText) {
    try {
      const res = await fetch("/api/prefs", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(patch),
      });
      const p = await res.json();
      autoReconnectEnabled = !!p.auto_reconnect;
      currentWidthMm = Number(p.width_physical_mm || 240);
      renderPrefsUi();
      if (noteText) prefsNote.textContent = noteText;
    } catch (_) {
      prefsNote.textContent = "保存设置失败，请检查与盒子的连接";
    }
  }

  btnAutoReconnect.addEventListener("click", () => {
    const next = !autoReconnectEnabled;
    savePrefs(
      { auto_reconnect: next },
      next ? "已开启事件驱动自动邀请（打开页面 / 手机连入蓝牙或 Wi-Fi 时自动邀请一次）" : "已关闭自动邀请"
    );
  });

  for (const b of dpiButtons) {
    b.addEventListener("click", () => {
      const mm = Number(b.dataset.mm);
      savePrefs(
        { width_physical_mm: mm },
        `已切换显示密度 (${b.textContent} / ${mm}mm)，下次重连 CarPlay 生效`
      );
    });
  }

  btnVideoAllow.addEventListener("click", () => {
    videoAllowed = !videoAllowed;
    btnVideoAllow.textContent = videoAllowed ? "视频: P挡允许" : "视频: 仅音频";
    sendJson({ type: "set_video_allowed", allowed: videoAllowed });
  });

  function showVideoNotice(text) {
    if (!text) {
      videoNotice.classList.add("hidden");
      videoNotice.textContent = "";
    } else {
      videoNotice.textContent = text;
      videoNotice.classList.remove("hidden");
    }
  }

  function destroyHls() {
    if (activeHls) {
      try { activeHls.destroy(); } catch (_) {}
      activeHls = null;
    }
  }

  function sendVideoReport(state, reason = null, error = null) {
    if (!activeVideoUuid) return;
    sendJson({
      type: "video_report",
      uuid: activeVideoUuid,
      state,
      position: Number.isFinite(videoEl.currentTime) ? videoEl.currentTime : 0,
      duration: Number.isFinite(videoEl.duration) ? videoEl.duration : 0,
      rate: videoEl.paused ? 0 : (videoEl.playbackRate || 1),
      ready_to_play: videoEl.readyState >= 2,
      reason,
      error,
    });
  }

  function ensureHlsJs() {
    if (window.Hls) return Promise.resolve(window.Hls);
    if (hlsLoadPromise) return hlsLoadPromise;
    hlsLoadPromise = new Promise((resolve) => {
      const s = document.createElement("script");
      s.src = "https://cdn.jsdelivr.net/npm/hls.js@1.5.17/dist/hls.min.js";
      s.async = true;
      s.onload = () => resolve(window.Hls || null);
      s.onerror = () => resolve(null);
      document.head.appendChild(s);
    });
    return hlsLoadPromise;
  }

  function stopCarPlayVideo(reportReason) {
    destroyHls();
    try { videoEl.pause(); } catch (_) {}
    videoEl.removeAttribute("src");
    videoEl.load();
    videoLayer.classList.add("hidden");
    showVideoNotice("");
    if (reportReason && activeVideoUuid) {
      sendVideoReport("stopped", reportReason, null);
    }
    activeVideoUuid = "";
  }

  async function handleVideoPlaybackCommand(cmd) {
    if (cmd.action === "insert_item") {
      destroyHls();
      activeVideoUuid = cmd.uuid || "item-0";
      videoTitle.textContent = cmd.title ? `CarPlay 视频 · ${cmd.title}` : "CarPlay 视频播放";
      hideHud();
      overlay.classList.add("hidden");
      videoLayer.classList.remove("hidden");
      showVideoNotice("");

      if (cmd.is_tls_enabled) {
        showVideoNotice("该视频来自 iPhone 本地加密文件（需 TLS-PSK），当前版本暂仅支持在线 HTTP/HTTPS 视频源");
        sendVideoReport("stopped", "interrupted", "local_tls_psk_unsupported");
        return;
      }

      const rawUrl = cmd.url || "";
      const proxiedUrl = `/api/video/proxy?url=${encodeURIComponent(rawUrl)}`;
      const isHls = /\.m3u8(\?|$)/i.test(rawUrl);
      const startPos = Number(cmd.start_position || 0);

      const startPlayback = () => {
        if (startPos > 0.5 && Number.isFinite(videoEl.duration)) {
          try { videoEl.currentTime = startPos; } catch (_) {}
        }
        videoEl.play().catch(() => {
          showVideoNotice("浏览器拦截了自动播放，请点击画面播放按钮");
        });
      };

      if (isHls && !videoEl.canPlayType("application/vnd.apple.mpegurl")) {
        const HlsCtor = await ensureHlsJs();
        if (HlsCtor && HlsCtor.isSupported()) {
          activeHls = new HlsCtor({ enableWorker: true, lowLatencyMode: false });
          activeHls.loadSource(proxiedUrl);
          activeHls.attachMedia(videoEl);
          activeHls.on(HlsCtor.Events.MANIFEST_PARSED, startPlayback);
          activeHls.on(HlsCtor.Events.ERROR, (_, data) => {
            if (data && data.fatal) {
              showVideoNotice(`HLS 播放失败: ${data.details || data.type}`);
              sendVideoReport("stopped", "interrupted", data.details || "hls_error");
            }
          });
          sendVideoReport("loading");
          return;
        }
      }

      videoEl.src = proxiedUrl;
      videoEl.onloadedmetadata = () => {
        if (startPos > 0.5) {
          try { videoEl.currentTime = startPos; } catch (_) {}
        }
        sendVideoReport(videoEl.paused ? "paused" : "playing");
      };
      videoEl.play().catch(() => {
        showVideoNotice("浏览器拦截了自动播放，请点击画面播放按钮");
      });
      sendVideoReport("loading");
    } else if (cmd.action === "set_rate") {
      if (cmd.rate <= 0) {
        videoEl.pause();
      } else {
        videoEl.playbackRate = cmd.rate;
        videoEl.play().catch(() => {});
      }
    } else if (cmd.action === "seek") {
      if (Number.isFinite(cmd.position)) {
        try { videoEl.currentTime = cmd.position; } catch (_) {}
      }
    } else if (cmd.action === "remove_item" || cmd.action === "stop") {
      stopCarPlayVideo(null);
    } else if (cmd.action === "audio_only") {
      if (cmd.enabled) {
        videoLayer.classList.add("hidden");
      } else if (activeVideoUuid) {
        videoLayer.classList.remove("hidden");
      }
    }
  }

  btnCloseVideo.addEventListener("click", () => {
    stopCarPlayVideo("user");
  });

  videoEl.addEventListener("playing", () => {
    showVideoNotice("");
    sendVideoReport("playing");
  });
  videoEl.addEventListener("pause", () => {
    if (!videoEl.ended && activeVideoUuid) sendVideoReport("paused");
  });
  videoEl.addEventListener("seeked", () => {
    sendVideoReport(videoEl.paused ? "paused" : "playing");
  });
  videoEl.addEventListener("ended", () => {
    stopCarPlayVideo("ended");
  });
  videoEl.addEventListener("error", () => {
    if (activeVideoUuid) {
      showVideoNotice("视频加载或解码失败（可能受 DRM 保护或格式不受支持）");
      sendVideoReport("stopped", "interrupted", "media_error");
    }
  });
  videoEl.addEventListener("timeupdate", () => {
    const now = performance.now();
    if (activeVideoUuid && now - lastVideoReportMs >= 1000) {
      lastVideoReportMs = now;
      sendVideoReport(videoEl.paused ? "paused" : "playing");
    }
  });

  // Compute exact rendered video rect inside object-fit: contain canvas so touch never drifts
  function getRenderedVideoRect() {
    const rect = canvas.getBoundingClientRect();
    const cw = canvas.width || rect.width || 1280;
    const ch = canvas.height || rect.height || 720;
    const videoAspect = cw / ch;
    const boxAspect = rect.width / Math.max(1, rect.height);
    let drawW = rect.width;
    let drawH = rect.height;
    let offsetX = 0;
    let offsetY = 0;
    if (boxAspect > videoAspect) {
      drawW = rect.height * videoAspect;
      offsetX = (rect.width - drawW) / 2;
    } else {
      drawH = rect.width / videoAspect;
      offsetY = (rect.height - drawH) / 2;
    }
    return { left: rect.left + offsetX, top: rect.top + offsetY, width: drawW, height: drawH };
  }

  // True 2-finger multitouch tracking with stable HID contact slots (0 and 1) for pinch-to-zoom
  const activeTouches = new Map(); // pointerId -> { slot, x_norm, y_norm, down }
  let lastTouchMoveSentMs = 0;
  let pendingTouchMoveTimer = null;

  function allocTouchSlot() {
    const used = new Set();
    for (const t of activeTouches.values()) used.add(t.slot);
    if (!used.has(0)) return 0;
    if (!used.has(1)) return 1;
    return -1;
  }

  function normCoords(ev) {
    const box = getRenderedVideoRect();
    return {
      x_norm: Math.max(0, Math.min(1, (ev.clientX - box.left) / Math.max(1, box.width))),
      y_norm: Math.max(0, Math.min(1, (ev.clientY - box.top) / Math.max(1, box.height))),
    };
  }

  function sendMultiTouchSnapshot() {
    if (pendingTouchMoveTimer) {
      clearTimeout(pendingTouchMoveTimer);
      pendingTouchMoveTimer = null;
    }
    const contacts = [];
    for (const t of activeTouches.values()) {
      contacts.push({
        slot: t.slot,
        x_norm: t.x_norm,
        y_norm: t.y_norm,
        down: t.down,
      });
    }
    if (contacts.length > 0) {
      lastTouchMoveSentMs = performance.now();
      sendJson({ type: "multi_touch", contacts });
    }
  }

  function scheduleThrottledTouchMove() {
    const now = performance.now();
    const elapsed = now - lastTouchMoveSentMs;
    if (elapsed >= 16) {
      sendMultiTouchSnapshot();
    } else if (!pendingTouchMoveTimer) {
      pendingTouchMoveTimer = setTimeout(() => {
        pendingTouchMoveTimer = null;
        if (activeTouches.size > 0) sendMultiTouchSnapshot();
      }, 16 - elapsed);
    }
  }

  canvas.addEventListener("pointerdown", (e) => {
    e.preventDefault();
    try { canvas.setPointerCapture(e.pointerId); } catch (_) {}
    let entry = activeTouches.get(e.pointerId);
    if (!entry) {
      const slot = allocTouchSlot();
      if (slot < 0) return; // CarPlay HID supports up to 2 simultaneous fingers
      entry = { slot, x_norm: 0, y_norm: 0, down: true };
      activeTouches.set(e.pointerId, entry);
    }
    const pos = normCoords(e);
    entry.x_norm = pos.x_norm;
    entry.y_norm = pos.y_norm;
    entry.down = true;
    sendMultiTouchSnapshot();
  });

  canvas.addEventListener("pointermove", (e) => {
    const entry = activeTouches.get(e.pointerId);
    if (!entry) return;
    e.preventDefault();
    const pos = normCoords(e);
    entry.x_norm = pos.x_norm;
    entry.y_norm = pos.y_norm;
    entry.down = true;
    scheduleThrottledTouchMove();
  });

  function handlePointerRelease(e) {
    const entry = activeTouches.get(e.pointerId);
    if (!entry) return;
    e.preventDefault();
    try { canvas.releasePointerCapture(e.pointerId); } catch (_) {}
    const pos = normCoords(e);
    entry.x_norm = pos.x_norm;
    entry.y_norm = pos.y_norm;
    entry.down = false;
    sendMultiTouchSnapshot();
    activeTouches.delete(e.pointerId);
  }

  canvas.addEventListener("pointerup", handlePointerRelease);
  canvas.addEventListener("pointercancel", handlePointerRelease);

  window.addEventListener("pageshow", () => {
    if (document.activeElement && document.activeElement.blur) {
      document.activeElement.blur();
    }
    if (hasVideoFrame) requestKeyframeThrottled();
  });
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") {
      sendJson({ type: "ping" });
      if (hasVideoFrame) requestKeyframeThrottled();
    }
  });
  let resizeDebounceTimer = null;
  window.addEventListener("resize", () => {
    updateFullscreenButton();
    if (resizeDebounceTimer) clearTimeout(resizeDebounceTimer);
    resizeDebounceTimer = setTimeout(() => {
      resizeDebounceTimer = null;
      reportViewport();
    }, 500);
  });

  // Dead-socket heartbeat + Tesla D-gear VideoDecoder stall auto-recovery watchdog
  setInterval(() => {
    const now = Date.now();
    if (ws && ws.readyState === WebSocket.OPEN) {
      sendJson({ type: "ping" });
      if (now - lastWsRxMs > 7000) {
        console.warn("WebSocket silent >7s; forcing reconnect");
        try { ws.close(); } catch (_) {}
        return;
      }
      // If frames are actively arriving over WS, but VideoDecoder stopped outputting (Tesla D-gear HW pause),
      // auto-switch to software decoding and immediately request a fresh IDR keyframe!
      if (
        decoder &&
        framesFedSinceOut >= 15 &&
        now - lastDecodeFeedMs < 2000 &&
        now - lastFrameOutMs > 3000
      ) {
        console.warn("VideoDecoder stalled while frames arriving; switching to software decode & resetting");
        if (decodePref === "auto" && !runtimeForceSoftware) {
          runtimeForceSoftware = true;
          updateDecodeButton();
        }
        if (lastCodecArgs) {
          configureDecoder(lastCodecArgs.isH265, lastCodecArgs.desc, true);
        } else {
          lastConfigKey = null;
          try { decoder.close(); } catch (_) {}
          decoder = null;
        }
        framesFedSinceOut = 0;
        lastFrameOutMs = now;
        requestKeyframeThrottled();
      }
    }
  }, 2000);

  connectWs();
  refreshStatus();
  refreshBluetooth();
  refreshTls();
  refreshPrefs();
  updateNightButton();
  updateDecodeButton();
  setInterval(refreshStatus, 5000);
  setInterval(() => {
    if (!overlay.classList.contains("hidden")) {
      refreshBluetooth();
      refreshTls();
    }
  }, 3000);
})();
