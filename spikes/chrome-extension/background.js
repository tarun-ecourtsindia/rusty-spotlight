// Keep one WebSocket open to Rusty Spotlight, send this profile's
// normal-window tabs whenever they change, and carry out what Rusty asks:
// switch to or close a tab, open an address, pause or resume YouTube, reload
// this extension. Plain MV3, no build.

const ADDRESS = 'ws://127.0.0.1:47321/chrome';
const RETRY = 3000;
const MAX_RETRY = 60000;
let socket;
let timer;
// Set once both sides proved themselves on the current socket.
let trusted = false;
// After a failed attempt the wait doubles, up to MAX_RETRY; tab events do
// not try again before `quietUntil`.
let retry = RETRY;
let retryTimer;
let quietUntil = 0;
// The tab list as last sent on the current socket: the same list is not sent twice.
let lastSent;

// A random token kept in this profile's extension storage. Rusty finds it in
// the profile's LevelDB files, which tells it which profile this is, and
// both sides prove they know it before any tab or command moves.
const token = chrome.storage.local.get('rustyToken').then(async stored => {
  if (stored.rustyToken) return stored.rustyToken;
  const value = 'rstok-' + crypto.randomUUID();
  await chrome.storage.local.set({rustyToken: value});
  return value;
});

const hex = bytes => [...new Uint8Array(bytes)].map(b => b.toString(16).padStart(2, '0')).join('');

async function hmac(key, message) {
  const encode = text => new TextEncoder().encode(text);
  const secret = await crypto.subtle.importKey('raw', encode(key), {name: 'HMAC', hash: 'SHA-256'}, false, ['sign']);
  return hex(await crypto.subtle.sign('HMAC', secret, encode(message)));
}

async function sendTabs() {
  if (!socket || socket.readyState !== WebSocket.OPEN || !trusted) return;
  const tabs = await chrome.tabs.query({windowType: 'normal'});
  // Rusty reads only these three.
  const list = tabs
    .filter(tab => tab.id !== undefined && !tab.incognito)
    .map(tab => ({id: tab.id, title: tab.title || '', url: tab.url || ''}));
  const text = JSON.stringify({type: 'tabs', tabs: list});
  if (text === lastSent || !socket || socket.readyState !== WebSocket.OPEN || !trusted) return;
  lastSent = text;
  socket.send(text);
}

function scheduleTabs() {
  clearTimeout(timer);
  timer = setTimeout(() => sendTabs().catch(() => {}), 150);
}

function safeAddress(text) {
  try {
    const url = new URL(text);
    return ['http:', 'https:'].includes(url.protocol) && url.hostname && !url.username && !url.password;
  } catch { return false; }
}

// Runs inside a YouTube page, serialised by Chrome: keep it self-contained.
async function controlYouTubeVideo(action) {
  const video = document.querySelector('video');
  if (action === 'getState') return {success: true, isPlaying: !!video && !video.paused && !video.ended};
  if (!video) return {success: false, error: 'No video found in this YouTube tab'};
  if (action === 'pause') video.pause();
  else {
    try { await video.play(); } catch (error) { return {success: false, error: String(error?.message || error)}; }
  }
  return {success: true};
}

let lastPlayed;

async function youtubeTabs() {
  // A discarded tab is not playing and cannot run a script.
  return (await chrome.tabs.query({url: '*://*.youtube.com/*'})).filter(tab => !tab.incognito && !tab.discarded && tab.id !== undefined);
}

async function video(tabId, action) {
  const [frame] = await chrome.scripting.executeScript({target: {tabId}, func: controlYouTubeVideo, args: [action]});
  const reply = frame?.result;
  if (!reply?.success) throw new Error(reply?.error || 'YouTube did not answer');
  return reply;
}

// Pause every playing video in this profile (or only `tabId`); answers how
// many, and how many tabs could not be checked: those may be playing, so
// Rusty then starts nothing.
async function pause(tabId) {
  const tabs = (await youtubeTabs()).filter(tab => tabId === undefined || tab.id === tabId);
  let paused = 0;
  let failed = 0;
  for (const tab of tabs) {
    try {
      const state = await video(tab.id, 'getState');
      if (state.isPlaying) {
        await video(tab.id, 'pause');
        lastPlayed = tab.id;
        paused++;
      }
    } catch { failed++; }
  }
  if (tabId !== undefined && failed) throw new Error('That YouTube tab did not answer');
  return {paused, failed};
}

// Play `tabId`, else the video paused last, else the active one, else any.
async function resume(tabId) {
  const tabs = await youtubeTabs();
  const order = tabId !== undefined ? [tabId] : [...new Set([
    ...tabs.filter(tab => tab.id === lastPlayed).map(tab => tab.id),
    ...tabs.filter(tab => tab.active).map(tab => tab.id),
    ...tabs.map(tab => tab.id),
  ])];
  let reason = 'No YouTube video to play';
  for (const id of order) {
    try {
      await video(id, 'play');
      lastPlayed = id;
      return {resumed: 1};
    } catch (error) { reason = String(error?.message || error); }
  }
  throw new Error(reason);
}

async function perform(message) {
  if (message.type === 'close') {
    await chrome.tabs.remove(message.tabId);
    return {};
  }
  if (message.type === 'pause') return pause(message.tabId);
  if (message.type === 'resume') return resume(message.tabId);
  if (message.type === 'activate') {
    const tab = await chrome.tabs.get(message.tabId);
    if (tab.incognito) throw new Error('Private tabs are not used');
    await chrome.tabs.update(tab.id, {active: true});
    // The tab is switched; a window that will not take focus (full screen,
    // another Space) is not a failure.
    await chrome.windows.update(tab.windowId, {focused: true}).catch(() => {});
    return {};
  }
  if (!safeAddress(message.url)) throw new Error('Only http and https addresses open');
  const windows = await chrome.windows.getAll({windowTypes: ['normal']});
  const target = windows.find(w => w.focused && !w.incognito) || windows.find(w => !w.incognito);
  if (target) {
    await chrome.tabs.create({windowId: target.id, url: message.url, active: true});
    await chrome.windows.update(target.id, {focused: true}).catch(() => {});
  } else {
    await chrome.windows.create({url: message.url, focused: true});
  }
  return {};
}

// `soon`: an event, not the retry timer; it waits out a backoff.
function connect(soon) {
  if (socket && socket.readyState <= WebSocket.OPEN) return;
  if (soon && Date.now() < quietUntil) return;
  clearTimeout(retryTimer);
  const current = new WebSocket(ADDRESS);
  socket = current;
  trusted = false;
  lastSent = undefined;
  let proven = false; // this socket's own handshake
  const nonce = hex(crypto.getRandomValues(new Uint8Array(16)));
  current.onopen = () => {
    current.send(JSON.stringify({type: 'hello', version: 2, extension_version: chrome.runtime.getManifest().version, nonce}));
  };
  current.onmessage = async event => {
    let message;
    try { message = JSON.parse(event.data); } catch { return; }
    if (!proven) {
      // Rusty proves it read this profile's token; anything else is ignored.
      if (message.type !== 'prove' || typeof message.nonce !== 'string' || message.nonce.length < 16 || !Array.isArray(message.proofs)) return;
      const secret = await token;
      if (!message.proofs.includes(await hmac(secret, 'rusty:' + nonce))) {
        current.close(); // not Rusty, or it cannot read Chrome's files yet: backs off
        return;
      }
      const info = await chrome.identity.getProfileUserInfo({accountStatus: 'ANY'}).catch(() => ({}));
      current.send(JSON.stringify({type: 'identify', proof: await hmac(secret, 'ext:' + message.nonce), email: info.email || ''}));
      proven = true;
      trusted = socket === current;
      retry = RETRY;
      await sendTabs();
      return;
    }
    if (message.type === 'ping') current.send('{"type":"pong"}');
    else if (message.type === 'reload') chrome.runtime.reload();
    else if (['activate', 'open', 'close', 'pause', 'resume'].includes(message.type)) {
      perform(message)
        .then(data => ({ok: true, data}), error => ({ok: false, error: String(error?.message || error)}))
        .then(reply => current.send(JSON.stringify({type: 'result', id: message.id, ...reply})));
    }
  };
  current.onclose = () => {
    if (socket !== current) return; // replaced: the newer socket retries
    socket = undefined;
    trusted = false;
    // A working link that closed (Rusty restarting) is tried again soon;
    // each failed attempt after that waits twice as long, with jitter.
    const wait = retry * (0.8 + Math.random() * 0.4);
    if (!proven) retry = Math.min(retry * 2, MAX_RETRY);
    quietUntil = Date.now() + wait;
    clearTimeout(retryTimer);
    retryTimer = setTimeout(() => connect(false), wait);
  };
}

// Only changes to the tab set, a title or an address are sent: switching
// tabs or windows, or a page that is still loading, sends nothing.
const changed = () => { connect(true); scheduleTabs(); };
for (const event of [chrome.tabs.onCreated, chrome.tabs.onRemoved, chrome.tabs.onReplaced,
  chrome.tabs.onAttached, chrome.tabs.onDetached]) {
  event.addListener(changed);
}
chrome.tabs.onUpdated.addListener((tabId, change) => {
  if ('title' in change || 'url' in change) changed();
});
// Also mends a missed event: an unchanged list is not sent.
chrome.alarms.create('reconnect', {periodInMinutes: 0.5});
chrome.alarms.onAlarm.addListener(changed);
chrome.runtime.onStartup.addListener(() => connect(false));
chrome.runtime.onInstalled.addListener(() => connect(false));
connect(false);
