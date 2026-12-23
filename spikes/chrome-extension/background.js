// Keep one WebSocket open to Rusty Spotlight, send this profile's
// normal-window tabs whenever they change, and carry out what Rusty asks:
// switch to or close a tab, open an address, pause or resume YouTube, reload
// this extension. Plain MV3, no build.

const ADDRESS = 'ws://127.0.0.1:47321/chrome';
let socket;
let timer;

// A random token kept in this profile's extension storage. Rusty finds it in
// the profile's LevelDB files to learn which profile this is.
const token = chrome.storage.local.get('rustyToken').then(async stored => {
  if (stored.rustyToken) return stored.rustyToken;
  const value = 'rstok-' + crypto.randomUUID();
  await chrome.storage.local.set({rustyToken: value});
  return value;
});

async function sendTabs() {
  if (!socket || socket.readyState !== WebSocket.OPEN) return;
  const tabs = await chrome.tabs.query({windowType: 'normal'});
  const list = tabs
    .filter(tab => tab.id !== undefined && !tab.incognito)
    .map(tab => ({id: tab.id, windowId: tab.windowId, title: tab.title || '', url: tab.url || '', active: tab.active}));
  socket.send(JSON.stringify({type: 'tabs', tabs: list}));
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
  if (!video) return {success: false, error: 'No video found in this YouTube tab'};
  if (action === 'getState') return {success: true, isPlaying: !video.paused && !video.ended};
  if (action === 'pause') video.pause();
  else {
    try { await video.play(); } catch (error) { return {success: false, error: String(error?.message || error)}; }
  }
  return {success: true};
}

let lastPlayed;

async function youtubeTabs() {
  return (await chrome.tabs.query({url: '*://*.youtube.com/*'})).filter(tab => !tab.incognito && tab.id !== undefined);
}

async function video(tabId, action) {
  const [frame] = await chrome.scripting.executeScript({target: {tabId}, func: controlYouTubeVideo, args: [action]});
  const reply = frame?.result;
  if (!reply?.success) throw new Error(reply?.error || 'YouTube did not answer');
  return reply;
}

// Pause every playing video in this profile (or only `tabId`); answers how many.
async function pause(tabId) {
  const tabs = (await youtubeTabs()).filter(tab => tabId === undefined || tab.id === tabId);
  let paused = 0;
  for (const tab of tabs) {
    const state = await video(tab.id, 'getState').catch(() => null);
    if (state?.isPlaying) {
      await video(tab.id, 'pause');
      lastPlayed = tab.id;
      paused++;
    }
  }
  return {paused};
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
    await chrome.windows.update(tab.windowId, {focused: true});
    return {};
  }
  if (!safeAddress(message.url)) throw new Error('Only http and https addresses open');
  const windows = await chrome.windows.getAll({windowTypes: ['normal']});
  const target = windows.find(w => w.focused && !w.incognito) || windows.find(w => !w.incognito);
  if (target) {
    await chrome.tabs.create({windowId: target.id, url: message.url, active: true});
    await chrome.windows.update(target.id, {focused: true});
  } else {
    await chrome.windows.create({url: message.url, focused: true});
  }
  return {};
}

function connect() {
  if (socket && socket.readyState <= WebSocket.OPEN) return;
  const current = new WebSocket(ADDRESS);
  socket = current;
  current.onopen = async () => {
    const info = await chrome.identity.getProfileUserInfo({accountStatus: 'ANY'}).catch(() => ({}));
    current.send(JSON.stringify({type: 'hello', version: 1, extension_version: chrome.runtime.getManifest().version,
      email: info.email || '', token: await token}));
    await sendTabs();
  };
  current.onmessage = event => {
    const message = JSON.parse(event.data);
    if (message.type === 'ping') current.send('{"type":"pong"}');
    else if (message.type === 'reload') chrome.runtime.reload();
    else if (['activate', 'open', 'close', 'pause', 'resume'].includes(message.type)) {
      perform(message)
        .then(data => ({ok: true, data}), error => ({ok: false, error: String(error?.message || error)}))
        .then(reply => current.send(JSON.stringify({type: 'result', id: message.id, ...reply})));
    }
  };
  current.onclose = () => {
    if (socket === current) socket = undefined;
    // Rusty restarting: try again soon. The alarm covers longer outages.
    setTimeout(connect, 3000);
  };
}

for (const event of [chrome.tabs.onCreated, chrome.tabs.onUpdated, chrome.tabs.onRemoved, chrome.tabs.onActivated,
  chrome.tabs.onAttached, chrome.tabs.onDetached, chrome.windows.onFocusChanged]) {
  event.addListener(() => { connect(); scheduleTabs(); });
}
chrome.alarms.create('reconnect', {periodInMinutes: 0.5});
chrome.alarms.onAlarm.addListener(connect);
chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
connect();
