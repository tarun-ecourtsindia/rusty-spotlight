// Phase 0 spike: keep one WebSocket open to Rusty Spotlight and send this
// profile's normal-window tabs whenever they change. Plain MV3, no build step.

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

function connect() {
  if (socket && socket.readyState <= WebSocket.OPEN) return;
  const current = new WebSocket(ADDRESS);
  socket = current;
  current.onopen = async () => {
    const info = await chrome.identity.getProfileUserInfo({accountStatus: 'ANY'}).catch(() => ({}));
    current.send(JSON.stringify({type: 'hello', version: 1, email: info.email || '', token: await token}));
    await sendTabs();
  };
  current.onmessage = event => {
    const message = JSON.parse(event.data);
    if (message.type === 'ping') current.send('{"type":"pong"}');
  };
  current.onclose = () => {
    if (socket === current) socket = undefined;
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
