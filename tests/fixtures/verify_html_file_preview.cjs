"use strict";

const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const { spawn, spawnSync } = require("node:child_process");
const { fileURLToPath, pathToFileURL } = require("node:url");

function fail(message) {
  throw new Error(message);
}

function requireEnv(key, expected) {
  if (process.env[key] !== expected) {
    fail(`hosted HTML preview guard failed: ${key}`);
  }
}

function childPath(root, candidate, label) {
  const relative = path.relative(root, candidate);
  if (!relative || relative === "." || relative.startsWith("..") || path.isAbsolute(relative)) {
    fail(`${label} escaped the synthetic preview directory`);
  }
}

function pathKey(value) {
  return path.resolve(value).replaceAll("/", "\\").toLowerCase();
}

function pngInfo(bytes, label) {
  const signature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  if (
    bytes.length < 24 ||
    !bytes.subarray(0, 8).equals(signature) ||
    bytes.toString("ascii", 12, 16) !== "IHDR"
  ) {
    fail(`${label} is not a valid PNG header`);
  }
  return {
    width: bytes.readUInt32BE(16),
    height: bytes.readUInt32BE(20),
    sha256: crypto.createHash("sha256").update(bytes).digest("hex"),
    bytes: bytes.length,
  };
}

function delay(milliseconds) {
  return new Promise(resolve => setTimeout(resolve, milliseconds));
}

async function fetchJson(url) {
  const response = await fetch(url);
  if (!response.ok) {
    fail(`DevTools endpoint returned HTTP ${response.status}`);
  }
  return response.json();
}

async function waitForDevTools(profileDirectory, edgeProcess, getLaunchError, timeoutMs) {
  const activePortPath = path.join(profileDirectory, "DevToolsActivePort");
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (getLaunchError()) {
      fail(`could not launch preinstalled Edge: ${getLaunchError().message}`);
    }
    if (edgeProcess.exitCode !== null) {
      fail(`Edge exited before opening DevTools (exit ${edgeProcess.exitCode})`);
    }
    try {
      const lines = fs.readFileSync(activePortPath, "utf8").trim().split(/\r?\n/);
      const port = Number(lines[0]);
      const browserPath = (lines[1] ?? "").replace(/^\//, "");
      if (Number.isInteger(port) && port > 0 && browserPath.startsWith("devtools/browser/")) {
        return port;
      }
    } catch {
      // Edge has not created the file yet.
    }
    await delay(100);
  }
  fail("Edge did not publish DevToolsActivePort before the timeout");
}

class CdpConnection {
  constructor(url) {
    this.nextId = 0;
    this.pending = new Map();
    this.listeners = new Set();
    this.socket = new WebSocket(url);
    this.opened = new Promise((resolve, reject) => {
      this.socket.addEventListener("open", resolve, { once: true });
      this.socket.addEventListener(
        "error",
        () => reject(new Error("CDP WebSocket connection failed")),
        { once: true }
      );
    });
    this.socket.addEventListener("message", event => {
      let message;
      try {
        message = JSON.parse(String(event.data));
      } catch (error) {
        this.rejectPending(error);
        return;
      }
      if (Number.isInteger(message.id)) {
        const pending = this.pending.get(message.id);
        if (pending) {
          clearTimeout(pending.timeout);
          this.pending.delete(message.id);
          if (message.error) {
            pending.reject(new Error(`CDP ${pending.method}: ${message.error.message}`));
          } else {
            pending.resolve(message.result ?? {});
          }
        }
        return;
      }
      if (typeof message.method === "string") {
        for (const listener of this.listeners) {
          listener(message);
        }
      }
    });
    this.socket.addEventListener("close", () => {
      this.rejectPending(new Error("CDP WebSocket closed"));
    });
  }

  async send(method, params = {}) {
    await this.opened;
    const id = ++this.nextId;
    return new Promise((resolve, reject) => {
      const timeout = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`CDP command timed out: ${method}`));
      }, 15000);
      this.pending.set(id, { method, resolve, reject, timeout });
      try {
        this.socket.send(JSON.stringify({ id, method, params }));
      } catch (error) {
        clearTimeout(timeout);
        this.pending.delete(id);
        reject(error);
      }
    });
  }

  onEvent(listener) {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  waitForEvent(method, timeoutMs) {
    return new Promise((resolve, reject) => {
      const unsubscribe = this.onEvent(message => {
        if (message.method === method) {
          clearTimeout(timeout);
          unsubscribe();
          resolve(message.params ?? {});
        }
      });
      const timeout = setTimeout(() => {
        unsubscribe();
        reject(new Error(`Timed out waiting for CDP event ${method}`));
      }, timeoutMs);
    });
  }

  rejectPending(error) {
    for (const [id, pending] of this.pending) {
      clearTimeout(pending.timeout);
      pending.reject(error);
      this.pending.delete(id);
    }
  }

  close() {
    if (this.socket.readyState === WebSocket.OPEN || this.socket.readyState === WebSocket.CONNECTING) {
      this.socket.close();
    }
  }
}

function valueFromEvaluation(response, label) {
  if (response.exceptionDetails) {
    fail(`${label} threw inside the unmodified page context`);
  }
  return response.result?.value;
}

function filePathFromUrl(url) {
  const parsed = new URL(url);
  return parsed.protocol === "file:" ? path.resolve(fileURLToPath(parsed)) : null;
}

function waitForChildExit(child, timeoutMs) {
  if (child.exitCode !== null || child.signalCode !== null) {
    return Promise.resolve();
  }
  return new Promise(resolve => {
    const timeout = setTimeout(resolve, timeoutMs);
    child.once("exit", () => {
      clearTimeout(timeout);
      resolve();
    });
  });
}

async function main() {
  for (const [key, expected] of [
    ["LASSOINK_RUN_HTML_FILE_PREVIEW", "1"],
    ["LASSOINK_EXPECTED_REPOSITORY", "Herzchens/LassoInk"],
    ["GITHUB_REPOSITORY", "Herzchens/LassoInk"],
    ["LASSOINK_EXPECTED_EVENT", "pull_request"],
    ["GITHUB_EVENT_NAME", "pull_request"],
    ["LASSOINK_EXPECTED_HEAD_REPOSITORY", "Herzchens/LassoInk"],
    ["LASSOINK_EXPECTED_BASE_REF", "main"],
    ["CI", "true"],
    ["GITHUB_ACTIONS", "true"],
    ["RUNNER_ENVIRONMENT", "github-hosted"],
    ["RUNNER_OS", "Windows"],
    ["RUNNER_ARCH", "X64"],
  ]) {
    requireEnv(key, expected);
  }
  if (process.platform !== "win32" || process.arch !== "x64") {
    fail("HTML file preview requires hosted Windows x64");
  }
  if (typeof WebSocket !== "function" || typeof fetch !== "function") {
    fail("the hosted Node runtime must provide builtin WebSocket and fetch");
  }

  const headSha = process.env.LASSOINK_EXPECTED_HEAD_SHA ?? "";
  if (!/^[0-9a-f]{40}$/.test(headSha)) {
    fail("the exact PR head SHA is invalid");
  }
  const expectedHeadRef = process.env.LASSOINK_EXPECTED_HEAD_REF ?? "";
  if (!expectedHeadRef || process.env.GITHUB_HEAD_REF !== expectedHeadRef) {
    fail("the hosted PR head ref is empty or differs from the workflow guard");
  }
  const outputRoot = path.resolve(process.env.LASSOINK_HTML_FILE_PREVIEW_OUT ?? "");
  const runnerTemp = path.resolve(process.env.RUNNER_TEMP ?? "");
  if (path.dirname(outputRoot).toLowerCase() !== runnerTemp.toLowerCase()) {
    fail("the preview output directory must be a direct child of RUNNER_TEMP");
  }
  const manifestBytes = fs.readFileSync(path.join(outputRoot, "proof.json"));
  const manifestSha256 = crypto.createHash("sha256").update(manifestBytes).digest("hex");
  const manifest = JSON.parse(manifestBytes.toString("utf8"));
  if (manifest.head_sha !== headSha) {
    fail("the fixture manifest is not bound to the exact PR head SHA");
  }
  if (manifest.head_ref !== expectedHeadRef) {
    fail("the fixture manifest head ref differs from the workflow guard");
  }
  if (
    manifest.expected_csp !==
    "default-src 'none'; img-src 'self'; base-uri 'none'; form-action 'none'"
  ) {
    fail("the fixture manifest does not contain the strict production CSP");
  }

  const htmlPath = path.resolve(manifest.html_path);
  const pngPath = path.resolve(manifest.png_path);
  childPath(outputRoot, htmlPath, "published HTML");
  childPath(outputRoot, pngPath, "published PNG");
  if (path.basename(htmlPath) !== "index.html" || path.basename(pngPath) !== "selected-region.png") {
    fail("the published file names do not match the production export bundle");
  }
  const publishedDirectory = path.dirname(htmlPath);
  if (pathKey(path.dirname(pngPath)) !== pathKey(path.join(publishedDirectory, "assets"))) {
    fail("the PNG is not in the production bundle assets directory");
  }
  if (!fs.existsSync(htmlPath) || !fs.existsSync(pngPath)) {
    fail("the production publisher did not create both HTML and PNG files");
  }
  const frozenPng = pngInfo(fs.readFileSync(pngPath), "published PNG");
  if (
    frozenPng.sha256 !== manifest.png_sha256 ||
    frozenPng.width !== manifest.png_width ||
    frozenPng.height !== manifest.png_height
  ) {
    fail("the published PNG differs from the production fixture manifest");
  }

  const edgeExe = process.env.LASSOINK_EDGE_EXE ?? "";
  if (!edgeExe || !fs.existsSync(edgeExe)) {
    fail("the preinstalled Microsoft Edge executable was not found");
  }
  const profileDirectory = path.join(outputRoot, "edge-profile");
  if (fs.existsSync(profileDirectory)) {
    fail("the isolated Edge profile directory already exists");
  }
  fs.mkdirSync(profileDirectory);
  const screenshotPath = path.join(outputRoot, "safe-synthetic-fixture.png");
  if (fs.existsSync(screenshotPath)) {
    fail("the synthetic screenshot path already exists");
  }
  const browserArgs = [
    "--headless=new",
    "--remote-debugging-port=0",
    `--user-data-dir=${profileDirectory}`,
    "--no-first-run",
    "--no-default-browser-check",
    `--window-size=${manifest.viewport_width},${manifest.viewport_height}`,
    "about:blank",
  ];
  const forbiddenBrowserArgs = [
    "--allow-file-access-from-files",
    "--disable-web-security",
    "--allow-running-insecure-content",
    "--no-sandbox",
  ];
  if (browserArgs.some(arg => forbiddenBrowserArgs.includes(arg))) {
    fail("a forbidden browser security-bypass flag was selected");
  }

  let edgeProcess = null;
  let launchError = null;
  let pageCdp = null;
  let browserCdp = null;
  try {
    edgeProcess = spawn(edgeExe, browserArgs, { stdio: "ignore", windowsHide: true });
    edgeProcess.on("error", error => {
      launchError = error;
    });
    const port = await waitForDevTools(profileDirectory, edgeProcess, () => launchError, 20000);
    const browserVersion = await fetchJson(`http://127.0.0.1:${port}/json/version`);
    if (typeof browserVersion.Browser !== "string" || !browserVersion.Browser.startsWith("Edg/")) {
      fail("the DevTools endpoint did not identify Microsoft Edge");
    }
    const browserSocketUrl = new URL(browserVersion.webSocketDebuggerUrl);
    if (
      browserSocketUrl.protocol !== "ws:" ||
      !["localhost", "127.0.0.1", "::1"].includes(browserSocketUrl.hostname) ||
      Number(browserSocketUrl.port) !== port
    ) {
      fail("the Edge DevTools WebSocket endpoint is not loopback-only");
    }
    browserCdp = new CdpConnection(browserVersion.webSocketDebuggerUrl);
    await browserCdp.opened;
    const targets = await fetchJson(`http://127.0.0.1:${port}/json/list`);
    const blankPage = targets.find(target => target.type === "page" && target.url === "about:blank");
    if (!blankPage?.webSocketDebuggerUrl) {
      fail("Edge did not expose its about:blank page target");
    }
    const pageSocketUrl = new URL(blankPage.webSocketDebuggerUrl);
    if (
      pageSocketUrl.protocol !== "ws:" ||
      !["localhost", "127.0.0.1", "::1"].includes(pageSocketUrl.hostname) ||
      Number(pageSocketUrl.port) !== port
    ) {
      fail("the Edge page DevTools WebSocket endpoint is not loopback-only");
    }
    pageCdp = new CdpConnection(blankPage.webSocketDebuggerUrl);
    await pageCdp.opened;

    const requests = [];
    const loadingFailures = [];
    const pageExceptions = [];
    const cspConsoleErrors = [];
    pageCdp.onEvent(message => {
      if (message.method === "Network.requestWillBeSent") {
        requests.push({
          requestId: message.params?.requestId ?? "",
          url: message.params?.request?.url ?? "",
          type: message.params?.type ?? "Other",
        });
      } else if (message.method === "Network.loadingFailed") {
        loadingFailures.push({
          requestId: message.params?.requestId ?? "",
          errorText: message.params?.errorText ?? "",
          blockedReason: message.params?.blockedReason ?? null,
        });
      } else if (message.method === "Runtime.exceptionThrown") {
        pageExceptions.push(message.params?.exceptionDetails?.text ?? "page exception");
      } else if (message.method === "Log.entryAdded") {
        const entry = message.params?.entry;
        if (
          entry?.level === "error" &&
          /content security policy|refused to load/i.test(entry.text ?? "")
        ) {
          cspConsoleErrors.push(entry.text);
        }
      }
    });

    await pageCdp.send("Network.enable");
    await pageCdp.send("Runtime.enable");
    await pageCdp.send("Page.enable");
    await pageCdp.send("Log.enable");
    await pageCdp.send("Emulation.setDeviceMetricsOverride", {
      width: manifest.viewport_width,
      height: manifest.viewport_height,
      deviceScaleFactor: 1,
      mobile: false,
    });
    const loaded = pageCdp.waitForEvent("Page.loadEventFired", 30000);
    const fileUrl = pathToFileURL(htmlPath).href;
    if (!fileUrl.startsWith("file:///")) {
      fail("the published index.html did not resolve to a file:/// URL");
    }
    const navigation = await pageCdp.send("Page.navigate", { url: fileUrl });
    if (navigation.errorText) {
      fail(`Edge failed to navigate to the published file URL: ${navigation.errorText}`);
    }
    await loaded;

    const pageExpression = `(() => {
      const root = document.documentElement;
      const main = document.querySelector("main");
      const transcript = main?.querySelector("p:not(.transcript-state)");
      const image = main?.querySelector("figure > img");
      const rect = element => {
        const value = element.getBoundingClientRect();
        return { left: value.left, top: value.top, right: value.right, bottom: value.bottom, width: value.width, height: value.height };
      };
      return {
        title: document.title,
        readyState: document.readyState,
        location: location.href,
        csp: document.querySelector('meta[http-equiv="Content-Security-Policy"]')?.content ?? null,
        transcriptText: transcript?.textContent ?? null,
        scriptCount: document.querySelectorAll("script").length,
        scriptMarker: window.__LASSOINK_HTML_PREVIEW_SCRIPT_RAN__ === true,
        handlerMarker: window.__LASSOINK_HTML_PREVIEW_HANDLER_RAN__ === true,
        onerrorAttributeCount: document.querySelectorAll("[onerror]").length,
        images: Array.from(document.images).map(item => ({
          src: item.getAttribute("src"),
          currentSrc: item.currentSrc,
          complete: item.complete,
          naturalWidth: item.naturalWidth,
          naturalHeight: item.naturalHeight,
          rect: rect(item),
        })),
        viewport: { width: innerWidth, height: innerHeight },
        root: { clientWidth: root.clientWidth, scrollWidth: root.scrollWidth, scrollHeight: root.scrollHeight },
        body: { clientWidth: document.body.clientWidth, scrollWidth: document.body.scrollWidth },
        main: main ? { clientWidth: main.clientWidth, scrollWidth: main.scrollWidth, rect: rect(main) } : null,
      };
    })()`;

    let pageSnapshot = null;
    const pageDeadline = Date.now() + 15000;
    while (Date.now() < pageDeadline) {
      const response = await pageCdp.send("Runtime.evaluate", {
        expression: pageExpression,
        returnByValue: true,
      });
      pageSnapshot = valueFromEvaluation(response, "read-only DOM inspection");
      if (
        pageSnapshot?.readyState === "complete" &&
        pageSnapshot.images?.length === 1 &&
        pageSnapshot.images[0].complete
      ) {
        break;
      }
      await delay(100);
    }
    if (!pageSnapshot?.images?.[0]?.complete) {
      fail("the production image did not reach the complete state");
    }
    const image = pageSnapshot.images[0];
    const imageCurrentSrcPath = image.currentSrc ? filePathFromUrl(image.currentSrc) : null;
    const pageLocationPath = pageSnapshot.location ? filePathFromUrl(pageSnapshot.location) : null;
    if (pageSnapshot.images.length !== 1) {
      fail("hostile markup created an unexpected image element");
    }
    const normalizedText = String(pageSnapshot.transcriptText ?? "").replace(/^\n|\n$/g, "");
    if (normalizedText !== manifest.expected_text) {
      fail("the browser did not render the expected Unicode/escaped transcript text");
    }
    if (pageSnapshot.csp !== manifest.expected_csp) {
      fail("the published HTML CSP differs from the strict production policy");
    }
    if (
      pageSnapshot.scriptCount !== 0 ||
      pageSnapshot.scriptMarker ||
      pageSnapshot.handlerMarker ||
      pageSnapshot.onerrorAttributeCount !== 0
    ) {
      fail("hostile markup executed or became active HTML in Edge");
    }
    if (
      image.src !== "assets/selected-region.png" ||
      !imageCurrentSrcPath ||
      pathKey(imageCurrentSrcPath) !== pathKey(pngPath) ||
      image.naturalWidth !== manifest.png_width ||
      image.naturalHeight !== manifest.png_height ||
      image.naturalWidth !== frozenPng.width ||
      image.naturalHeight !== frozenPng.height
    ) {
      fail("the browser image does not match the frozen published PNG");
    }
    if (
      !pageLocationPath ||
      pathKey(pageLocationPath) !== pathKey(htmlPath) ||
      pageSnapshot.viewport.width !== manifest.viewport_width ||
      pageSnapshot.viewport.height !== manifest.viewport_height ||
      pageSnapshot.root.scrollWidth > pageSnapshot.viewport.width ||
      pageSnapshot.body.scrollWidth > pageSnapshot.viewport.width ||
      pageSnapshot.main?.scrollWidth > pageSnapshot.main?.clientWidth ||
      image.rect.left < 0 ||
      image.rect.right > pageSnapshot.viewport.width
    ) {
      fail("the page or published PNG overflows the representative viewport");
    }
    const remoteRequests = requests.filter(request => /^https?:/i.test(request.url));
    const unexpectedProtocols = requests.filter(request => {
      const protocol = new URL(request.url).protocol;
      return protocol !== "file:" && protocol !== "about:";
    });
    if (remoteRequests.length !== 0 || unexpectedProtocols.length !== 0) {
      fail("the page requested an unexpected remote or non-file resource");
    }
    const pageFileFailures = loadingFailures.filter(failure => {
      const request = requests.find(candidate => candidate.requestId === failure.requestId);
      const failedPath = request ? filePathFromUrl(request.url) : null;
      return failedPath && pathKey(failedPath) === pathKey(pngPath);
    });
    if (
      pageFileFailures.length !== 0 ||
      cspConsoleErrors.length !== 0 ||
      pageExceptions.length !== 0
    ) {
      fail("a local image failed to load or the page reported a CSP/script error");
    }
    const frozenPngAfter = pngInfo(fs.readFileSync(pngPath), "published PNG after browser load");
    if (JSON.stringify(frozenPngAfter) !== JSON.stringify(frozenPng)) {
      fail("the published PNG changed while Edge was rendering the file URL");
    }

    const screenshot = await pageCdp.send("Page.captureScreenshot", {
      format: "png",
      fromSurface: true,
      captureBeyondViewport: true,
    });
    const screenshotBytes = Buffer.from(screenshot.data, "base64");
    fs.writeFileSync(screenshotPath, screenshotBytes, { flag: "wx" });
    const screenshotInfo = pngInfo(screenshotBytes, "safe synthetic browser screenshot");
    console.log("HTML_FILE_PREVIEW_RESULT=" + JSON.stringify({
      headSha,
      headRef: expectedHeadRef,
      manifestSha256,
      edge: browserVersion.Browser,
      protocolVersion: browserVersion["Protocol-Version"],
      node: process.version,
      fileScheme: new URL(fileUrl).protocol,
      fileUrl,
      requestedResourceTypes: requests.map(request => request.type),
      remoteRequests,
      csp: pageSnapshot.csp,
      transcriptMatched: true,
      scriptCount: pageSnapshot.scriptCount,
      imageCount: pageSnapshot.images.length,
      scriptMarker: pageSnapshot.scriptMarker,
      handlerMarker: pageSnapshot.handlerMarker,
      pngComplete: image.complete,
      pngSha256BeforeAndAfter: frozenPng.sha256,
      pngNaturalWidth: image.naturalWidth,
      pngNaturalHeight: image.naturalHeight,
      pngBytes: frozenPng.bytes,
      viewport: pageSnapshot.viewport,
      pageScrollWidth: pageSnapshot.root.scrollWidth,
      pageScrollHeight: pageSnapshot.root.scrollHeight,
      screenshotName: path.basename(screenshotPath),
      screenshotSha256: screenshotInfo.sha256,
      screenshotWidth: screenshotInfo.width,
      screenshotHeight: screenshotInfo.height,
    }));
  } finally {
    pageCdp?.close();
    if (browserCdp) {
      try {
        await browserCdp.send("Browser.close", {});
      } catch {
        browserCdp.close();
      }
    }
    if (edgeProcess) {
      await waitForChildExit(edgeProcess, 5000);
      if (edgeProcess.exitCode === null && edgeProcess.signalCode === null) {
        spawnSync("taskkill.exe", ["/PID", String(edgeProcess.pid), "/T", "/F"], {
          stdio: "ignore",
          windowsHide: true,
        });
        await waitForChildExit(edgeProcess, 5000);
      }
    }
  }
}

main().catch(error => {
  console.error(error?.stack ?? String(error));
  process.exitCode = 1;
});
