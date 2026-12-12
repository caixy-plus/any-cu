// Run with Electron on macOS against the installed daemon with Window Tuck enabled:
// node scripts/test-macos-tucked-toggle.cjs /path/to/Electron.app
const { createConnection } = require('node:net');
const { join } = require('node:path');
const { homedir, tmpdir } = require('node:os');
const { mkdtempSync, readFileSync, rmSync } = require('node:fs');
const { setTimeout: delay } = require('node:timers/promises');
const assert = require('node:assert/strict');

// open -W does not forward Electron's exit status. Check the success marker
// and remove the profile after Chromium finishes writing its shutdown state.
if (!process.versions.electron) {
  const electron = process.argv[2];
  assert(electron?.endsWith('/Electron.app'), 'pass the path to Electron.app');
  const tmp = mkdtempSync(join(tmpdir(), 'anycu-toggle-'));
  try {
    const log = join(tmp, 'test.log');
    const err = join(tmp, 'test.err');
    require('node:child_process').execFileSync('open', [
      '-gnW', '--stdout', log, '--stderr', err, electron, '--args', __filename, join(tmp, 'profile'),
    ]);
    const output = readFileSync(log, 'utf8');
    process.stdout.write(output);
    process.stderr.write(readFileSync(err, 'utf8'));
    assert(output.includes('PASS: off-display toggles'), 'Electron smoke failed');
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
  return;
}
const { app, BrowserWindow, screen } = require('electron');
app.setPath('userData', process.argv[2]);
app.setActivationPolicy('accessory');
app.commandLine.appendSwitch('force-renderer-accessibility');

function request(payload) {
  return new Promise((resolve, reject) => {
    const socket = createConnection(join(homedir(), '.anycu', 'anycu.sock'));
    let line = '';
    socket.setTimeout(10000, () => socket.destroy(Error('daemon timeout')));
    socket.on('error', reject).setEncoding('utf8').on('data', chunk => {
      line += chunk;
      if (line.includes('\n')) {
        socket.destroy();
        resolve(JSON.parse(line.split('\n')[0]));
      }
    });
    socket.write(JSON.stringify(payload) + '\n');
  });
}

const html = `<!doctype html><title>anyCu tuck test</title>
<style>
  #toggle, #cover, label { position:absolute; left:40px; top:100px; width:28px; height:16px; background:grey }
  #cover { display:none; background:blue }
  label { top:150px }
  label input { position:absolute; width:1px; height:1px; margin:0; top:8px; opacity:0 }
</style>
<div id="toggle" role="switch" tabindex="0" aria-label="Test switch" aria-checked="false"
  onclick="if(event.detail) this.ariaChecked=String(this.ariaChecked!=='true')"></div>
<label role="group" aria-label="Wrapper"><input id="tiny" aria-label="Compact" type="checkbox"></label>
<label role="group" aria-label="Row" style="top:190px;width:308px"><input id="wide" aria-label="Wide" type="checkbox"></label>
<div id="cover" role="button" aria-label="Obstruction"></div>
<script>window.clicks=[];document.addEventListener('click', e=>clicks.push(e.target.id), true)</script>`;

async function test() {
  const win = new BrowserWindow({ show: false, width: 400, height: 310, skipTaskbar: true });
  let focused = false;
  win.on('focus', () => { focused = true; });
  await win.loadURL('data:text/html;charset=utf-8,' + encodeURIComponent(html));
  win.showInactive();
  await delay(350);
  const { targets } = await request({ req: 'list_targets' });
  const target = targets.find(t => t.target.pid === process.pid && t.target.window_id > 0)?.target;
  assert(target, 'fixture window missing');
  const js = code => win.webContents.executeJavaScript(code);
  const failures = [];
  async function check(name, checked, expected, channel_pref = 'bg_msg') {
    const obs = await request({ req: 'observe', target, mode: 'tree', disable_diff: true });
    const line = obs.observation.tree_text.split('\n').find(l => l.includes(`"${name}"`));
    const [, ref_id, x, y, w, h] = line.match(/ref=(e\d+), @\((-?\d+),(-?\d+),(\d+)x(\d+)\)/);
    const before = await js('clicks.length');
    const r = await request({ req: 'check', target, channel_pref, checked,
      locator: { op: 'ref', ref_id, snapshot_id: obs.snapshot_id } });
    const b = win.getBounds();
    const point = { x: b.x + Number(x) + w / 2, y: b.y + Number(y) + h / 2 };
    assert(!screen.getAllDisplays().some(({ bounds: d }) => point.x >= d.x && point.x < d.x+d.width &&
      point.y >= d.y && point.y < d.y+d.height), 'test requires a tucked window and off-display control');
    await delay(90);
    const actual = await js(`({state:{"Test switch":toggle.ariaChecked==='true', Compact:tiny.checked,
      Wide:wide.checked}, events:clicks.slice(${before})})`);
    console.log(name, channel_pref, b.x, b.y, r.channel, r.verified, r.delivery_note, actual);
    try {
      const click = expected === 'click';
      const intercepted = expected === 'intercepted';
      assert.equal(r.data?.delivered ?? false, click || intercepted);
      assert.equal(r.verified, click || expected === 'noop');
      if (click) assert.equal(r.channel, channel_pref === 'auto' ? 'ax' : 'bg_msg');
      if (intercepted || expected === 'pending') assert.equal(r.data.pending, true);
      assert.equal(actual.state[name], r.verified ? checked : !checked);
      assert.deepEqual(actual.events, intercepted ? ['cover'] :
        !click ? [] : name === 'Compact' ? ['', 'tiny'] : ['toggle']);
    } catch (e) { failures.push(`${name} ${expected}: ${e.message}`); }
  }
  await check('Test switch', true, 'click');
  await check('Test switch', true, 'noop');
  await check('Test switch', false, 'click', 'auto');
  await js('cover.style.display="block"');
  await delay(200);
  await check('Test switch', true, 'blocked');
  await js(`cover.setAttribute("aria-hidden","true"); void 0`);
  await delay(200);
  await check('Test switch', true, 'click', 'auto');
  // Only an explicit pixel request can risk an AX-invisible interceptor.
  // An intercepted event must not report success or be sent twice.
  await check('Test switch', false, 'intercepted');
  await check('Test switch', false, 'pending');
  await check('Compact', true, 'click');
  await check('Wide', true, 'blocked');
  assert(!focused, 'fixture received focus');
  assert.deepEqual(failures, []);
  console.log('PASS: off-display toggles, idempotency, obstruction, ambiguous row, no focus');
}

app.whenReady().then(test).then(() => app.exit(0), e => {
  console.error(e);
  app.exit(1);
});
