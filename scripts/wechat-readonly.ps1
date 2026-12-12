# Run with PowerShell 7 on Windows while the local anyCu daemon is running.
# -ListOnly reports window IDs and sizes. -WindowId selects a main window explicitly.
[CmdletBinding()]
param(
    [switch]$ListOnly,
    [ValidateRange(1, [long]::MaxValue)][long]$WindowId
)

$ErrorActionPreference = 'Stop'
$options = @{ listOnly = $ListOnly.IsPresent; windowId = $WindowId } | ConvertTo-Json -Compress
$code = @'
const lock = await anycu.isScreenLocked();
if (lock.screen_locked !== false) return { status: 'screen_locked_or_unknown' };

const listing = await anycu.listTargets({ running_only: true });
if (listing.resp !== 'targets') throw new Error('Window enumeration failed');
const windows = listing.targets.filter(w => w.target.kind === 'desktop_window' &&
    /^(weixin|wechat)\.exe$/i.test(w.target.app_id));
const isMainTitle = w => /^(微信|微信电脑版|WeChat|Weixin)$/i.test(w.title.trim());
const inventory = windows.map(w => ({
    id: w.target.window_id, pid: w.target.pid, minimized: w.is_minimized,
    width: w.bounds?.width, height: w.bounds?.height, main_title: isMainTitle(w)
}));
if (options.listOnly || !windows.length) {
    return { status: windows.length ? 'window_list' : 'no_wechat_window', windows: inventory };
}
const candidates = windows.filter(w => options.windowId
    ? w.target.window_id === options.windowId : isMainTitle(w));
if (candidates.length !== 1) return { status: 'select_main_window', windows: inventory };
const main = candidates[0];
if (main.is_minimized) return { status: 'minimized', window_id: main.target.window_id };

const obs = await anycu.observe(main.target, {
    mode: 'full', include_ocr: true, disable_diff: true
});
if (obs.resp !== 'observed') return { status: 'observe_failed', code: obs.code };
if (obs.screen_locked || obs.window_minimized) return { status: 'window_unavailable' };
if (!obs.screenshot_id || !(obs.image_width > 0 && obs.image_height > 0)) {
    return { status: 'capture_unavailable' };
}
const textNodes = anycu.findNodes(obs, { role: 'OcrText' });
const normalize = s => (s ?? '').replace(/\s/g, '');
const labels = ['发起群聊', '添加朋友', '写笔记', '扫一扫', '收付款'];
// WinRT OCR can read a menu glyph as a short prefix, for example "8+添加朋友".
const menuLabel = name => {
    const text = normalize(name).replace(/^[\d\s+○◯·]{1,3}/u, '');
    return labels.find(label => label === text);
};
const names = new Set(textNodes.map(n => normalize(n.name)));
const result = {
    status: 'observed', window_id: main.target.window_id,
    image: { width: obs.image_width, height: obs.image_height },
    ocr_nodes: textNodes.length,
    visible_navigation: ['通讯录', '聊天', '收藏', '搜索'].filter(label => names.has(label)),
    plus_menu: 'not_verified'
};

// Compare OCR from an already-open popup with the same screen region in the main frame.
// A single matching word in a chat is insufficient evidence of an open menu.
const popups = windows.filter(w => w.target.pid === main.target.pid &&
    w.target.window_id !== main.target.window_id && !w.is_minimized && w.bounds &&
    main.bounds && w.bounds.width * w.bounds.height < main.bounds.width * main.bounds.height &&
    w.bounds.x < main.bounds.x + main.bounds.width && w.bounds.x + w.bounds.width > main.bounds.x &&
    w.bounds.y < main.bounds.y + main.bounds.height && w.bounds.y + w.bounds.height > main.bounds.y &&
    (w.title.endsWith(' · popup') || /^(Weixin|WeChat)$/i.test(w.title)));
for (const popup of popups) {
    const pop = await anycu.observe(popup.target, { mode: 'tree', include_ocr: true });
    if (pop.resp !== 'observed' || pop.screen_locked || pop.window_minimized) continue;
    const ownLabels = new Set(anycu.findNodes(pop, { role: 'OcrText' }).map(n => menuLabel(n.name)));
    const menuLabels = labels.filter(label => ownLabels.has(label));
    if (menuLabels.length < 2) continue;
    const b = popup.bounds;
    const regionLabels = new Set();
    for (const n of textNodes) {
        if (!n.bounds) continue;
        const x = n.bounds.x + n.bounds.width / 2;
        const y = n.bounds.y + n.bounds.height / 2;
        if (x >= b.x && x < b.x + b.width && y >= b.y && y < b.y + b.height) {
            regionLabels.add(menuLabel(n.name));
        }
    }
    const confirmed = menuLabels.filter(label => regionLabels.has(label));
    result.plus_menu = 'insufficient_matches_in_main';
    if (confirmed.length >= 2) {
        result.plus_menu = 'matching_labels';
        result.menu_labels = confirmed;
        break;
    }
}
return result;
'@

$request = @{
    req = 'run_script'
    scope = 'cell'
    timeout_ms = 30000
    code = "const options = $options;`n$code"
} | ConvertTo-Json -Compress
$pipe = [IO.Pipes.NamedPipeClientStream]::new('.', 'anycu-daemon.sock', 'InOut')
$reader = $null
$writer = $null
try {
    $pipe.Connect(3000)
    $utf8 = [Text.UTF8Encoding]::new($false)
    $writer = [IO.StreamWriter]::new($pipe, $utf8, 4096, $true)
    $reader = [IO.StreamReader]::new($pipe, $utf8, $false, 4096, $true)
    $writer.WriteLine($request)
    $writer.Flush()
    $line = $reader.ReadLineAsync()
    if (-not $line.Wait(40000)) { throw 'The anyCu daemon did not reply within 40 seconds.' }
    $reply = $line.Result | ConvertFrom-Json
    if ($reply.resp -ne 'script_result' -or -not $reply.ok) {
        throw "anyCu read-only observation failed. $($reply.error) $($reply.code)"
    }
    $reply.value | ConvertTo-Json -Depth 6
} finally {
    if ($reader) { $reader.Dispose() }
    if ($writer) { $writer.Dispose() }
    $pipe.Dispose()
}
