'use strict';
const SVC = '6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a00';
const CH_SETTINGS = '6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a01';
const CH_RESULT = '6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a02';
const CHUNK = 180;
const MASK = '•••';
const BWS = [7800, 10400, 15600, 20800, 31250, 41700, 62500, 125000, 250000, 500000];
const params = new URLSearchParams(location.search);

const $ = id => document.getElementById(id);
const enc = new TextEncoder();
const dec = new TextDecoder();

// ---- mock device (?mock=1) -------------------------------------------------
if (params.get('mock') === '1') {
  const example = {
    version: '0.6.0+abc123', role: 'node', addr: 10, dest: 1, server_mode: 'local',
    local_url: 'http://loc-server.local:8080', vps_url: 'https://example.org',
    vps_key: MASK, gateway_key: MASK, wifi: [{ ssid: 'Home', pass: MASK }],
    radio: { freq_hz: 433920000, sf: 12, bw_hz: 125000, cr: 5, sync_word: 18, tx_power_dbm: 10 },
    future_key: 'kept'
  };
  const mk = () => Object.assign(new EventTarget(), {});
  const settings = mk(), result = mk();
  let buf = '';
  settings.readValue = async () => new DataView(enc.encode(JSON.stringify(example)).buffer);
  settings.writeValueWithResponse = async v => {
    const s = dec.decode(v);
    if (s === '{"save":true}') {
      window.__mockWritten = buf;
      setTimeout(() => {
        result.value = new DataView(enc.encode('ok').buffer);
        result.dispatchEvent(new Event('characteristicvaluechanged'));
      }, 300);
    } else buf += s;
  };
  result.startNotifications = async () => result;
  const server = {
    connected: true, connect: async () => server,
    disconnect() {},
    getPrimaryService: async () => ({
      getCharacteristic: async u => (u === CH_SETTINGS ? settings : result)
    })
  };
  const device = Object.assign(new EventTarget(), { name: 'LOC node 10', gatt: server });
  Object.defineProperty(navigator, 'bluetooth', {
    configurable: true, value: { requestDevice: async () => device }
  });
}

// ---- state -------------------------------------------------------------------
let device = null, chSettings = null, chResult = null, current = null, committed = false, disconnected = false;

function show(el, on) { el.hidden = !on; }

function setBanner(el, cls, text, list) {
  el.className = 'banner ' + cls;
  el.textContent = text;
  if (list && list.length) {
    const ul = document.createElement('ul');
    for (const e of list) { const li = document.createElement('li'); li.textContent = e; ul.appendChild(li); }
    el.appendChild(ul);
  }
  el.hidden = false;
}

// ---- connect -------------------------------------------------------------------
async function connect() {
  const msg = $('conn-msg');
  msg.hidden = true;
  $('connect').disabled = true;
  try {
    device = await navigator.bluetooth.requestDevice({ filters: [{ services: [SVC] }] });
    disconnected = false;
    device.addEventListener('gattserverdisconnected', onDisconnected);
    const server = await device.gatt.connect();
    const svc = await server.getPrimaryService(SVC);
    chSettings = await svc.getCharacteristic(CH_SETTINGS);
    chResult = await svc.getCharacteristic(CH_RESULT);
    const dv = await chSettings.readValue();
    current = JSON.parse(dec.decode(dv));
    fill(current);
    show($('start'), false);
    show($('form'), true);
  } catch (e) {
    if (e && e.name === 'NotFoundError') {
      setBanner(msg, 'err', 'No device chosen. Make sure the device was started in the last 2 minutes and try again.');
    } else {
      setBanner(msg, 'err', 'Could not connect: ' + (e && e.message ? e.message : e));
    }
  } finally {
    $('connect').disabled = false;
  }
}

function onDisconnected() {
  disconnected = true;
  if (committed) return; // handled by the save flow
  if (!$('form').hidden) {
    setBanner($('result'), 'err', 'Bluetooth connection lost. The device may have timed out (it only advertises for 2 minutes after start). Restart it and reconnect.');
    $('save').disabled = true;
  }
}

// ---- form <-> settings ---------------------------------------------------------
function wifiRow(i, n) {
  const d = document.createElement('div');
  d.className = 'net';
  d.innerHTML = '<h3></h3><label>SSID<input type="text" autocapitalize="none" autocomplete="off" spellcheck="false"></label>' +
    '<label>Password<input type="password" autocomplete="off"></label>';
  d.querySelector('h3').textContent = 'Network ' + (i + 1);
  const [ssid, pass] = d.querySelectorAll('input');
  ssid.dataset.wifi = 'ssid'; pass.dataset.wifi = 'pass';
  ssid.value = n && n.ssid || ''; pass.value = n && n.pass || '';
  return d;
}

function fill(s) {
  $('f-name').textContent = device && device.name || '(unnamed)';
  $('f-version').textContent = s.version || '?';
  $('role').value = s.role === 'gateway' ? 'gateway' : 'node';
  $('addr').value = s.addr ?? '';
  $('dest').value = s.dest ?? '';
  $('server_mode').value = s.server_mode === 'vps' ? 'vps' : 'local';
  for (const k of ['local_url', 'vps_url', 'vps_key', 'gateway_key']) $(k).value = s[k] ?? '';
  const w = $('wifi'); w.textContent = '';
  const nets = Array.isArray(s.wifi) ? s.wifi : [];
  for (let i = 0; i < 2; i++) w.appendChild(wifiRow(i, nets[i]));
  const r = s.radio || {};
  const bw = $('bw'); bw.textContent = '';
  const list = BWS.includes(r.bw_hz) || r.bw_hz == null ? BWS : [...BWS, r.bw_hz].sort((a, b) => a - b);
  for (const b of list) bw.add(new Option(b / 1000 + ' kHz', b));
  $('freq').value = r.freq_hz != null ? +(r.freq_hz / 1e6).toFixed(6) : '';
  $('sf').value = r.sf ?? '';
  bw.value = r.bw_hz ?? 125000;
  $('cr').value = r.cr ?? 5;
  $('sync').value = r.sync_word ?? '';
  $('txp').value = r.tx_power_dbm ?? '';
  updateRole();
}

function updateRole() {
  const gw = $('role').value === 'gateway';
  show($('node-fields'), !gw);
  show($('gw-fields'), gw);
  updateMode();
}
function updateMode() {
  const gw = $('role').value === 'gateway', vps = $('server_mode').value === 'vps';
  for (const k of ['local_url', 'gateway_key']) $(k).closest('label').hidden = !(gw && !vps);
  for (const k of ['vps_url', 'vps_key']) $(k).closest('label').hidden = !(gw && vps);
  for (const e of document.querySelectorAll('[data-err=local_url]')) e.hidden = !(gw && !vps);
  for (const e of document.querySelectorAll('[data-err=vps_url], [data-err=vps_key]')) e.hidden = !(gw && vps);
}

const isInt = v => Number.isInteger(v);
const num = id => { const t = $(id).value.trim(); return t === '' ? NaN : Number(t); };

// Build the settings object from the form (starting from the device's own copy so
// unknown keys survive) and collect validation errors keyed by field.
function collect() {
  const errs = {};
  const s = JSON.parse(JSON.stringify(current));
  const gw = $('role').value === 'gateway';
  s.role = gw ? 'gateway' : 'node';
  const addr = num('addr');
  if (!isInt(addr) || addr < 1 || addr > 65534) errs.addr = 'Enter a number from 1 to 65534.';
  s.addr = addr;
  if (!gw) {
    const dest = num('dest');
    if (!isInt(dest) || dest < 1 || dest > 65534) errs.dest = 'Enter a number from 1 to 65534.';
    else if (dest === addr) errs.dest = 'Must differ from this device\'s own number.';
    s.dest = dest;
  } else {
    s.server_mode = $('server_mode').value;
    s.local_url = $('local_url').value.trim();
    s.vps_url = $('vps_url').value.trim();
    s.vps_key = $('vps_key').value;
    s.gateway_key = $('gateway_key').value;
    const urlOk = u => /^https?:\/\/\S+$/i.test(u);
    if (s.server_mode === 'local' && !urlOk(s.local_url)) errs.local_url = 'Must start with http:// or https://';
    if (s.server_mode === 'vps' && !urlOk(s.vps_url)) errs.vps_url = 'Must start with http:// or https://';
    if (s.server_mode === 'vps' && s.vps_key !== MASK && !/^[A-Za-z0-9._åäöÅÄÖ-]{1,64}$/.test(s.vps_key))
      errs.vps_key = 'Only letters (a-z, å, ä, ö), digits, . _ - and no spaces (1-64 characters).';
  }
  const nets = [];
  for (const row of document.querySelectorAll('#wifi .net')) {
    const ssid = row.querySelector('[data-wifi=ssid]').value.trim();
    const pass = row.querySelector('[data-wifi=pass]').value;
    if (ssid) nets.push({ ssid, pass });
  }
  if (nets.length > 2) errs.wifi = 'At most 2 networks.';
  s.wifi = nets;
  const r = Object.assign({}, s.radio);
  const mhz = num('freq');
  if (!(mhz >= 410 && mhz <= 493) && !(mhz >= 850 && mhz <= 930)) errs.freq = 'Must be 410-493 or 850-930 MHz.';
  r.freq_hz = Math.round(mhz * 1e6);
  const sf = num('sf');
  if (!isInt(sf) || sf < 7 || sf > 12) errs.sf = 'Enter 7 to 12.';
  r.sf = sf;
  r.bw_hz = Number($('bw').value);
  r.cr = Number($('cr').value);
  const sync = num('sync');
  if (!isInt(sync) || sync < 0 || sync > 255) errs.sync = 'Enter 0 to 255.';
  r.sync_word = sync;
  const p = num('txp');
  if (!isInt(p) || p < 2 || p > 20) errs.txp = 'Enter 2 to 20.';
  r.tx_power_dbm = p;
  s.radio = r;
  delete s.version; // read-only
  return { s, errs };
}

const FIELD_INPUT = { addr: 'addr', dest: 'dest', local_url: 'local_url', vps_url: 'vps_url', freq: 'freq', sf: 'sf', sync: 'sync', txp: 'txp' };

function showErrors(errs) {
  for (const e of document.querySelectorAll('[data-err]')) { e.textContent = errs[e.dataset.err] || ''; }
  for (const k in FIELD_INPUT) $(FIELD_INPUT[k]).classList.toggle('bad', !!errs[k]);
  const first = Object.keys(errs)[0];
  if (first) {
    if (['freq', 'sf', 'sync', 'txp'].includes(first)) $('adv').open = true;
    const el = $(FIELD_INPUT[first]);
    if (el) el.scrollIntoView({ block: 'center' });
  }
}

// ---- save ----------------------------------------------------------------------
async function save(ev) {
  ev.preventDefault();
  const res = $('result');
  res.hidden = true;
  const { s, errs } = collect();
  showErrors(errs);
  if (Object.keys(errs).length) {
    setBanner(res, 'err', 'Fix the marked fields first.');
    return;
  }
  if (disconnected || !device.gatt.connected) {
    setBanner(res, 'err', 'Not connected. Restart the device and connect again.');
    return;
  }
  $('save').disabled = true;
  committed = false;
  try {
    const bytes = enc.encode(JSON.stringify(s));
    await chResult.startNotifications();
    const outcome = new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error('timeout')), 10000);
      chResult.addEventListener('characteristicvaluechanged', e => {
        clearTimeout(t); resolve(dec.decode(e.target.value));
      }, { once: true });
      device.addEventListener('gattserverdisconnected', () => {
        clearTimeout(t); reject(new Error('disconnected'));
      }, { once: true });
    });
    outcome.catch(() => {}); // avoid unhandled rejection before we await it
    setBanner(res, 'warn', 'Sending...');
    for (let i = 0; i < bytes.length; i += CHUNK) {
      await chSettings.writeValueWithResponse(bytes.slice(i, i + CHUNK));
    }
    committed = true;
    await chSettings.writeValueWithResponse(enc.encode('{"save":true}'));
    const text = (await outcome).trim();
    if (text === 'ok') {
      setBanner(res, 'ok', 'Saved — the device restarts.');
    } else {
      let list;
      try { list = JSON.parse(text); } catch (_) { list = [text]; }
      setBanner(res, 'err', 'The device rejected the settings:', Array.isArray(list) ? list.map(String) : [String(list)]);
      committed = false;
      $('save').disabled = false;
    }
  } catch (e) {
    if (e.message === 'timeout') setBanner(res, 'err', 'No answer from the device within 10 seconds. Try again.');
    else if (e.message === 'disconnected' || disconnected) setBanner(res, 'err', committed
      ? 'The device disconnected before confirming. It may have restarted; reconnect to check the settings.'
      : 'Bluetooth connection lost while sending. Restart the device and reconnect.');
    else setBanner(res, 'err', 'Save failed: ' + (e && e.message ? e.message : e));
    $('save').disabled = disconnected;
    committed = false;
  }
}

// ---- init ----------------------------------------------------------------------
$('connect').addEventListener('click', connect);
$('form').addEventListener('submit', save);
$('role').addEventListener('change', updateRole);
$('server_mode').addEventListener('change', updateMode);
if (!navigator.bluetooth) {
  show($('nobt'), true);
  $('connect').disabled = true;
}
if (params.get('mock') === '1' && params.get('auto') === '1') connect();
if ('serviceWorker' in navigator && location.protocol !== 'file:') {
  navigator.serviceWorker.register('sw.js').catch(() => {});
}
