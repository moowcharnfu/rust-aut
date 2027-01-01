const invoke = window.__TAURI__.tauri.invoke;
const listen = window.__TAURI__.event.listen;

const state = {
  scripts: [],
  current: null,
  recording: false,
  replaying: false,
  busy: false,
  recordingPath: null,
  secretResolve: null,
  secretReturnFocus: null,
  restoring: false,
  starting: false,
  validating: false,
  closeConfirmPending: false,
  refreshing: false,
  refreshQueued: false,
  generation: null,
  currentDirty: false,
  pendingEvents: [],
  warnings: [],
  refreshRequestId: 0,
};

const elements = {
  scriptList: document.querySelector("#scriptList"),
  scriptCount: document.querySelector("#scriptCount"),
  scriptTitle: document.querySelector("#scriptTitle"),
  scriptPath: document.querySelector("#scriptPath"),
  steps: document.querySelector("#steps"),
  emptyState: document.querySelector("#emptyState"),
  saveButton: document.querySelector("#saveButton"),
  dryRunButton: document.querySelector("#dryRunButton"),
  replayButton: document.querySelector("#replayButton"),
  recordButton: document.querySelector("#recordButton"),
  stopButton: document.querySelector("#stopButton"),
  openButton: document.querySelector("#openButton"),
  refreshButton: document.querySelector("#refreshButton"),
  permissionButton: document.querySelector("#permissionButton"),
  permissionText: document.querySelector("#permissionText"),
  statusText: document.querySelector("#statusText"),
  speedInput: document.querySelector("#speedInput"),
  strictInput: document.querySelector("#strictInput"),
  fallbackInput: document.querySelector("#fallbackInput"),
  cookieInput: document.querySelector("#cookieInput"),
  validateSessionButton: document.querySelector("#validateSessionButton"),
  secretModal: document.querySelector("#secretModal"),
  secretFields: document.querySelector("#secretFields"),
  secretHint: document.querySelector("#secretHint"),
  secretConfirm: document.querySelector("#secretConfirm"),
  secretCancel: document.querySelector("#secretCancel"),
  log: document.querySelector("#log"),
};

function clearNode(node) {
  while (node.firstChild) node.removeChild(node.firstChild);
}

function setStatus(text) {
  elements.statusText.textContent = text;
}

function log(message, kind = "") {
  const line = document.createElement("div");
  line.className = "log-line " + kind;
  const time = new Date().toLocaleTimeString("zh-CN", { hour12: false });
  line.textContent = "[" + time + "] " + String(message).slice(0, 2000);
  elements.log.appendChild(line);
  while (elements.log.children.length > 500) elements.log.removeChild(elements.log.firstChild);
  elements.log.scrollTop = elements.log.scrollHeight;
}

function setDirty(dirty) {
  state.currentDirty = dirty;
  invoke("set_dirty", { dirty: dirty }).catch(function (error) {
    console.warn("设置脏状态失败:", error);
  });
}

function setBusy(busy) {
  state.busy = busy;
  const running = state.recording || state.replaying;
  elements.recordButton.disabled = busy || running;
  elements.openButton.disabled = busy || running;
  elements.replayButton.disabled = busy || running || !state.current || state.currentDirty;
  elements.dryRunButton.disabled = busy || running || !state.current || state.currentDirty;
  elements.saveButton.disabled = busy || running || !state.current;
  elements.validateSessionButton.disabled = busy || running || state.validating;
  elements.stopButton.disabled = !running || state.starting;
  elements.stopButton.textContent = state.replaying ? "停止回放" : "停止录制";
}

async function refreshScripts() {
  if (state.refreshing) {
    state.refreshQueued = true;
    return;
  }
  state.refreshing = true;
  const requestId = ++state.refreshRequestId;
  try {
    const result = await invoke("list_scripts", {});
    if (requestId !== state.refreshRequestId) return;
    state.scripts = result.scripts;
    const previousWarnings = state.warnings;
    state.warnings = result.warnings || [];
    state.warnings.forEach(function (warning) {
      if (previousWarnings.indexOf(warning) < 0) log("脚本扫描警告：" + warning, "warn");
    });
    if (result.truncated) log("脚本列表或警告过多，已截断显示", "warn");
    renderScripts();
  } catch (error) {
    if (requestId === state.refreshRequestId) log("读取脚本目录失败：" + error, "error");
  } finally {
    state.refreshing = false;
    if (state.refreshQueued) {
      state.refreshQueued = false;
      refreshScripts();
    }
  }
}

function displayName(script, path) {
  if (script.name && script.name.trim()) return script.name;
  const parts = (path || "").split(/[\\/]/);
  const file = parts[parts.length - 1].replace(/\.json$/i, "").trim();
  return file || "未命名脚本";
}

function renderScripts() {
  clearNode(elements.scriptList);
  elements.scriptCount.textContent = state.scripts.length + " 个脚本";
  for (const script of state.scripts) {
    const button = document.createElement("button");
    button.className = "script-item";
    if (state.current && state.current.path === script.path) {
      button.classList.add("active");
      button.setAttribute("aria-current", "true");
    }
    const title = document.createElement("strong");
    title.textContent = script.name;
    const meta = document.createElement("small");
    meta.textContent = script.stepCount + " 步 · " + formatTime(script.recordedAt);
    button.appendChild(title);
    button.appendChild(meta);
    button.addEventListener("click", function () {
      openScript(script.path);
    });
    elements.scriptList.appendChild(button);
  }
}

async function openScript(path) {
  if (state.busy || state.recording || state.replaying) return;
  if (state.currentDirty && !window.confirm("当前脚本尚未成功保存，确定丢弃并打开其他脚本吗？")) return;
  setBusy(true);
  setStatus("正在读取脚本");
  try {
    const script = await invoke("load_script", { path: path });
    state.current = Object.assign({}, script, { path: path });
    setDirty(false);
    renderScript(script, path);
    renderScripts();
    log("已打开 " + (script.name || path), "success");
  } catch (error) {
    log("打开脚本失败：" + error, "error");
  } finally {
    setBusy(false);
    setStatus("就绪");
  }
}

function renderScript(script, path) {
  elements.scriptTitle.textContent = displayName(script, path);
  elements.scriptPath.textContent = path;
  elements.emptyState.classList.add("hidden");
  elements.steps.classList.remove("hidden");
  clearNode(elements.steps);
  script.steps.forEach(function (step, index) {
    const details = document.createElement("details");
    details.className = "step";
    const summary = document.createElement("summary");
    const indexNode = document.createElement("span");
    indexNode.className = "step-index";
    indexNode.textContent = String(index + 1).padStart(2, "0");
    const typeNode = document.createElement("span");
    typeNode.className = "step-type";
    typeNode.textContent = step.action.type;
    const labelNode = document.createElement("span");
    labelNode.className = "step-label";
    labelNode.textContent = describeStep(step.action);
    const delayNode = document.createElement("span");
    delayNode.className = "step-delay";
    delayNode.textContent = step.delayMs + " ms";
    summary.appendChild(indexNode);
    summary.appendChild(typeNode);
    summary.appendChild(labelNode);
    summary.appendChild(delayNode);
    const pre = document.createElement("pre");
    pre.textContent = JSON.stringify(step.action, null, 2);
    details.appendChild(summary);
    details.appendChild(pre);
    elements.steps.appendChild(details);
  });
  setBusy(state.busy);
}

function describeStep(action) {
  switch (action.type) {
    case "launch":
      return "启动 " + (action.app.name || action.app.bundleId || "应用");
    case "click":
      return (action.target.app && action.target.app.name || "当前应用") + " · " +
        (action.target.title || action.target.identifier || action.target.role);
    case "typeText":
      return "<文本 " + action.text.length + " 字符>";
    case "typeSecret":
      return "运行时密码 · " + action.key;
    case "key":
      return ((action.modifiers || []).join("+") + " " + action.key).trim();
    case "rawKey":
      return ("keycode=" + action.keyCode + " " + (action.modifiers || []).join("+")).trim();
    case "scroll":
      var scrollDir = action.direction === "up" || action.direction === "down"
        ? "上下" : "左右";
      return "滚动 " + scrollDir + " " + action.amount + " 格";
    case "drag":
      return "拖拽 (" + action.from[0].toFixed(1) + ", " + action.from[1].toFixed(1) + ") → (" +
        action.to[0].toFixed(1) + ", " + action.to[1].toFixed(1) + ")";
    case "wait":
      return action.ms + " ms";
    case "assert":
      return (action.target.title || action.target.identifier || action.target.role) + " · " +
        (action.attribute || "exists");
    default:
      return action.type;
  }
}

function truncateUtf8(value, maxBytes) {
  let result = "";
  let bytes = 0;
  for (const character of value) {
    const codePoint = character.codePointAt(0);
    const size = codePoint <= 0x7f ? 1 : (codePoint <= 0x7ff ? 2 : (codePoint <= 0xffff ? 3 : 4));
    if (bytes + size > maxBytes) break;
    result += character;
    bytes += size;
  }
  return result;
}

async function startRecording() {
  if (state.restoring || state.busy || state.recording || state.replaying) return;
  if (state.currentDirty && !window.confirm("当前脚本尚未成功保存，确定丢弃并开始新录制吗？")) return;
  setBusy(true);
  try {
    const path = await invoke("pick_save_path", {});
    if (!path) return;
    if (state.restoring || state.recording || state.replaying) return;
    state.recordingPath = path;
    state.starting = true;
    setBusy(true);
    setStatus("正在启动录制");
    log("开始录制；切换到目标应用执行操作，随时按 ESC 停止（ESC 不会写入脚本）。", "warn");
    state.generation = await invoke("start_recording", {
      path: path,
      name: truncateUtf8((path.split(/[\\/]/).pop() || "录制脚本").replace(/\.json$/i, "").trim(), 256) || "录制脚本",
      maxSeconds: null,
    });
    setDirty(false);
    state.recording = true;
    let status = null;
    try {
      status = await invoke("current_operation", {});
    } catch (statusError) {
      log("录制已启动，但状态同步失败；仍可点击停止", "warn");
    }
    if (status) {
      state.recording = status.operation === "recording";
      state.replaying = status.operation === "replay";
      state.generation = status.generation;
    }
    state.starting = false;
    drainPendingEvents();
  } catch (error) {
    state.starting = false;
    try {
      const status = await invoke("current_operation", {});
      state.recording = status.operation === "recording";
      state.replaying = status.operation === "replay";
      state.generation = status.generation;
      if (!status.operation) state.recordingPath = null;
    } catch (statusError) {
      if (state.generation === null) {
        state.recording = false;
        state.recordingPath = null;
      }
    }
    log("录制失败：" + error, "error");
  } finally {
    state.starting = false;
    setBusy(false);
    setStatus(state.recording ? "正在录制" : "就绪");
  }
}

async function stopOperation() {
  if (state.generation === null) return;
  try {
    await invoke("stop_operation", { expectedGeneration: state.generation });
    if (state.recording || state.replaying) setStatus("正在停止");
  } catch (error) {
    log("停止失败：" + error, "error");
  }
}

async function saveScript() {
  if (!state.current || state.busy) return;
  let path = state.current.path;
  setBusy(true);
  try {
    if (!path) path = await invoke("pick_save_path", {});
    if (!path) return;
    try {
      await invoke("set_saving", { saving: true });
    } catch (error) {
      log("设置保存状态失败: " + error, "error");
    }
    const script = Object.assign({}, state.current);
    delete script.path;
    await invoke("save_script", { path: path, script: script });
    state.current.path = path;
    setDirty(false);
    renderScript(state.current, path);
    log("脚本已保存（0600）", "success");
    await refreshScripts();
  } catch (error) {
    log("保存失败：" + error, "error");
  } finally {
    try {
      await invoke("set_saving", { saving: false });
    } catch (error) {
      log("清除保存状态失败: " + error, "error");
    }
    setBusy(false);
  }
}

function requiredSecretKeys(script) {
  const keys = [];
  (script.steps || []).forEach(function (step) {
    if (step.action && step.action.type === "typeSecret" && keys.indexOf(step.action.key) === -1) {
      keys.push(step.action.key);
    }
  });
  return keys;
}

function closeSecretModal(value) {
  const resolve = state.secretResolve;
  const returnFocus = state.secretReturnFocus;
  state.secretResolve = null;
  state.secretReturnFocus = null;
  elements.secretModal.classList.add("hidden");
  document.body.classList.remove("modal-open");
  elements.secretFields.querySelectorAll("input").forEach(function (input) { input.value = ""; });
  clearNode(elements.secretFields);
  if (returnFocus && returnFocus.focus) setTimeout(function () { returnFocus.focus(); }, 0);
  if (resolve) resolve(value);
}

function collectSecrets(script) {
  const keys = requiredSecretKeys(script);
  if (!keys.length) return Promise.resolve({});
  return new Promise(function (resolve) {
    clearNode(elements.secretFields);
    elements.secretHint.textContent = "密码仅用于本次回放，不会写入脚本或日志。";
    keys.forEach(function (key) {
      const label = document.createElement("label");
      label.className = "secret-field";
      const name = document.createElement("span");
      name.textContent = key;
      const input = document.createElement("input");
      input.type = "password";
      input.autocomplete = "new-password";
      input.spellcheck = false;
      input.dataset.secretKey = key;
      label.appendChild(name);
      label.appendChild(input);
      elements.secretFields.appendChild(label);
    });
    state.secretResolve = resolve;
    state.secretReturnFocus = document.activeElement;
    document.body.classList.add("modal-open");
    elements.secretModal.classList.remove("hidden");
    const first = elements.secretFields.querySelector("input");
    if (first) first.focus();
  });
}

function confirmSecrets() {
  const secrets = Object.create(null);
  let complete = true;
  const inputs = elements.secretFields.querySelectorAll("input");
  inputs.forEach(function (input) {
    if (!input.value) {
      complete = false;
      input.focus();
    } else {
      secrets[input.dataset.secretKey] = input.value;
    }
  });
  if (!complete) {
    elements.secretHint.textContent = "请输入所有运行时密码后再继续。";
    return;
  }
  closeSecretModal(secrets);
}

async function replay(dryRun) {
  if (!state.current || state.currentDirty || state.busy || state.recording || state.replaying) return;
  const speed = Number(elements.speedInput.value || 1);
  const strict = elements.strictInput.checked;
  const fallback = elements.fallbackInput.checked;
  if (strict && fallback) {
    log("strict 与坐标回退不能同时启用", "error");
    return;
  }
  let secrets = {};
  if (!dryRun) {
    setBusy(true);
    secrets = await collectSecrets(state.current);
    if (secrets === null) {
      setBusy(false);
      return;
    }
  }
  state.replaying = true;
  state.starting = true;
  setBusy(true);
  setStatus(dryRun ? "正在 Dry Run" : "正在回放");
  log(dryRun ? "开始 Dry Run" : "开始回放");
  try {
    const generation = await invoke("start_replay", {
      path: state.current.path,
      request: {
        speed: speed,
        dryRun: dryRun,
        strict: strict,
        allowCoordinateFallback: fallback,
        secrets: secrets,
      },
    });
    if (state.replaying) state.generation = generation;
    state.starting = false;
    drainPendingEvents();
    setBusy(false);
  } catch (error) {
    state.starting = false;
    try {
      const status = await invoke("current_operation", {});
      state.recording = status.operation === "recording";
      state.replaying = status.operation === "replay";
      state.generation = status.generation;
    } catch (statusError) {
      state.replaying = false;
    }
    log("回放失败：" + error, "error");
    setBusy(false);
    setStatus(state.recording ? "正在录制" : (state.replaying ? "正在回放" : "就绪"));
  } finally {
    Object.keys(secrets).forEach(function (key) { delete secrets[key]; });
    elements.secretFields.querySelectorAll("input").forEach(function (input) { input.value = ""; });
  }
}

async function checkPermissions() {
  try {
    const info = await invoke("doctor_status", {});
    const ok = info.accessibility && info.keyboard && info.mouse;
    elements.permissionButton.className = "status-pill " + (ok ? "ok" : "warn");
    elements.permissionButton.textContent = ok ? "权限正常" : "权限不足";
    elements.permissionText.textContent = "AX " + (info.accessibility ? "✓" : "✗") +
      " · 键盘 " + (info.keyboard ? "✓" : "✗") +
      " · 鼠标 " + (info.mouse ? "✓" : "✗") +
      " · 应用 " + info.appCount;
    log("权限检查：AX=" + info.accessibility + "，键盘=" + info.keyboard + "，鼠标=" + info.mouse, ok ? "success" : "warn");
    for (const warning of info.warnings || []) {
      log("环境提示：" + warning, "warn");
    }
  } catch (error) {
    log("权限检查失败：" + error, "error");
  }
}

async function validateSession() {
  if (state.validating) return;
  state.validating = true;
  elements.validateSessionButton.disabled = true;
  const snapshot = elements.cookieInput.value;
  try {
    let cookies;
    try {
      cookies = snapshot.trim() ? JSON.parse(snapshot) : [];
    } catch (error) {
      log("Cookie 配置无效：JSON 格式错误", "error");
      return;
    }
    const config = { cookies: cookies, localStorage: {}, sessionStorage: {} };
    const summary = await invoke("validate_session", { config: config });
    if (elements.cookieInput.value === snapshot) {
      log("Cookie 配置有效：" + summary, "success");
      // 仅在校验成功后清除输入框中的敏感内容，失败时保留用户输入以便修正。
      elements.cookieInput.value = "";
    } else {
      log("Cookie 配置已变更，请重新校验当前内容", "warn");
    }
  } catch (error) {
    if (elements.cookieInput.value === snapshot) {
      log("Cookie 配置无效：结构校验失败", "error");
    } else {
      log("Cookie 配置已变更，请重新校验当前内容", "warn");
    }
  } finally {
    state.validating = false;
    setBusy(state.busy);
  }
}

function formatTime(millis) {
  if (!millis) return "未知时间";
  return new Date(millis).toLocaleString("zh-CN", { hour12: false });
}

elements.refreshButton.addEventListener("click", refreshScripts);
elements.openButton.addEventListener("click", async function () {
  if (state.busy || state.recording || state.replaying) return;
  setBusy(true);
  try {
    const path = await invoke("pick_script", {});
    if (path) {
      setBusy(false);
      await openScript(path);
    }
  } catch (error) {
    log("选择脚本失败：" + error, "error");
  } finally {
    setBusy(false);
  }
});
elements.recordButton.addEventListener("click", startRecording);
elements.stopButton.addEventListener("click", stopOperation);
elements.saveButton.addEventListener("click", saveScript);
elements.dryRunButton.addEventListener("click", function () { replay(true); });
elements.replayButton.addEventListener("click", function () { replay(false); });
elements.permissionButton.addEventListener("click", checkPermissions);
elements.validateSessionButton.addEventListener("click", validateSession);
elements.secretConfirm.addEventListener("click", confirmSecrets);
elements.secretCancel.addEventListener("click", function () { closeSecretModal(null); });
elements.secretModal.addEventListener("keydown", function (event) {
  if (event.key === "Escape") closeSecretModal(null);
  if (event.key === "Enter" && event.target.tagName === "INPUT") {
    event.preventDefault();
    confirmSecrets();
  }
  if (event.key === "Tab") {
    const focusable = Array.prototype.slice.call(
      elements.secretModal.querySelectorAll("input, button")
    ).filter(function (element) { return !element.disabled; });
    if (focusable.length) {
      event.preventDefault();
      const index = focusable.indexOf(document.activeElement);
      const direction = event.shiftKey ? -1 : 1;
      const next = (index + direction + focusable.length) % focusable.length;
      focusable[next].focus();
    }
  }
});

function drainPendingEvents() {
  const pending = state.pendingEvents;
  state.pendingEvents = [];
  pending.forEach(function (event) {
    if (event.type === "recording") handleRecordingFinished(event.result);
    else handleReplayFinished(event.result);
  });
}

function handleRecordingFinished(result) {
  if (result.generation !== undefined && state.generation !== null && result.generation !== state.generation) return;
  const savedPath = result.path || state.recordingPath;
  state.recording = false;
  state.starting = false;
  state.generation = null;
  setBusy(false);
  setStatus("就绪");
  if (result.error) log(result.error, "error");
  if (result.script) {
    state.current = Object.assign({}, result.script, { path: result.error ? null : savedPath });
    setDirty(Boolean(result.error));
    renderScript(result.script, savedPath || "未保存脚本");
    log("录制完成，共 " + result.script.steps.length + " 步", result.error ? "warn" : "success");
    refreshScripts();
  }
  state.recordingPath = null;
}

function handleReplayFinished(result) {
  if (result.generation !== undefined && state.generation !== null && result.generation !== state.generation) return;
  state.replaying = false;
  state.starting = false;
  state.generation = null;
  setBusy(false);
  setStatus("就绪");
  if (result.error) {
    log("回放失败：" + result.error, "error");
  } else if (result.report) {
    const report = result.report;
    if (report.failures && report.failures.length) {
      report.failures.forEach(function (failure) { log(failure, "error"); });
    }
    log("完成：" + report.passed + "/" + report.attempted + " 通过，失败 " + report.failed + "，耗时 " + report.elapsedMs + " ms", report.failed ? "error" : "success");
  }
}

const saveInProgressListener = listen("save-in-progress", function () {
  log("脚本正在保存，请稍后再关闭", "warn");
});

const confirmCloseListener = listen("confirm-close", async function () {
  if (state.closeConfirmPending) return;
  state.closeConfirmPending = true;
  try {
    if (window.confirm("当前脚本尚未成功保存，确定丢弃并退出吗？")) {
      setDirty(false);
      await invoke("confirm_close", {});
    } else {
      await invoke("cancel_close", {});
    }
  } catch (error) {
    log("关闭失败：" + error, "error");
  } finally {
    state.closeConfirmPending = false;
  }
});

const recordingFinishedListener = listen("recording-finished", function (event) {
  if (state.restoring || state.starting) {
    state.pendingEvents.push({ type: "recording", result: event.payload });
    return;
  }
  handleRecordingFinished(event.payload);
});

const replayFinishedListener = listen("replay-finished", function (event) {
  if (state.restoring || state.starting) {
    state.pendingEvents.push({ type: "replay", result: event.payload });
    return;
  }
  handleReplayFinished(event.payload);
});

async function restoreOperation() {
  state.restoring = true;
  setBusy(true);
  try {
    const status = await invoke("current_operation", {});
    state.recording = status.operation === "recording";
    state.replaying = status.operation === "replay";
    state.generation = status.generation;
    if (state.recording) {
      state.recording = true;
      setBusy(true);
      setStatus("正在录制");
      log("已恢复正在进行的录制；可点击停止录制。", "warn");
    } else if (state.replaying) {
      state.replaying = true;
      setBusy(true);
      setStatus("正在回放");
      log("已恢复正在进行的回放；可点击停止回放。", "warn");
    }
  } catch (error) {
    log("恢复任务状态失败：" + error, "error");
  } finally {
    state.restoring = false;
    drainPendingEvents();
    setBusy(false);
    if (!state.recording && !state.replaying) setStatus("就绪");
  }
}

window.addEventListener("pagehide", function () {
  invoke("set_dirty", { dirty: false }).catch(function (error) {
    console.warn("页面隐藏时清除脏状态失败:", error);
  });
});

window.addEventListener("beforeunload", function (event) {
  if (!state.currentDirty && !state.recording && !state.replaying) return;
  event.preventDefault();
  event.returnValue = "";
});

async function initialize() {
  state.restoring = true;
  setBusy(true);
  await Promise.all([recordingFinishedListener, replayFinishedListener, confirmCloseListener, saveInProgressListener]);
  refreshScripts();
  checkPermissions();
  await restoreOperation();
}

initialize();
