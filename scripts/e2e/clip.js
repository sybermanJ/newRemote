// 用法：node scripts/e2e/clip.js http://127.0.0.1:PORT（由 clip.sh 调用，DISPLAY 指向被控端 Xvfb）
const { chromium } = require('playwright');
const { execFileSync, spawn } = require('child_process');
const fs = require('fs');
const base = process.argv[2], T = process.env.E2E_TMP, CT = process.env.CLIPTOOL;
const results = [];
const check = (name, ok, extra = '') => results.push(`${ok ? 'PASS' : 'FAIL'} ${name} ${ok ? '' : extra}`);
const sleep = ms => new Promise(r => setTimeout(r, ms));
const remoteGet = () => execFileSync(CT, ['get'], { encoding: 'utf8', timeout: 10000 });
async function waitRemote(want, ms = 8000) {
  const t = Date.now(); let s = '';
  while (Date.now() - t < ms) { s = remoteGet(); if (want(s)) return [true, s]; await sleep(300); }
  return [false, s];
}
const holders = [];
const remoteSet = (...args) => { const p = spawn(CT, args, { stdio: 'ignore' }); holders.push(p); return p; };
// 模拟本机按 Ctrl+V：画面上的 keydown 先“武装”，随后的 paste 事件带上 DataTransfer
async function paste(page, build) {
  await page.evaluate(async src => {
    const dt = new DataTransfer();
    await (0, eval)(src)(dt);
    cv.focus();
    cv.dispatchEvent(new KeyboardEvent('keydown', { key: 'v', code: 'KeyV', ctrlKey: true, bubbles: true }));
    document.dispatchEvent(new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true }));
  }, build.toString());
}
(async () => {
  const browser = await chromium.launch();
  const ctx = await browser.newContext({ permissions: ['clipboard-read', 'clipboard-write'], acceptDownloads: true });
  const page = await ctx.newPage();
  page.on('pageerror', e => results.push('FAIL 页面错误 ' + e.message));
  await page.goto(base + '/login.html');
  await page.fill('#u', 'admin'); await page.fill('#p', 'pw'); await page.click('#b');
  await page.waitForURL(base + '/');
  await page.goto(base + '/?jpeg');
  await page.click('button[data-k="desktop"]');
  await page.waitForFunction(() => jpegFrames >= 2, null, { timeout: 20000 });
  await sleep(1500);   // Agent 剪贴板线程记下基线

  // 1) 本机 → 远端：富文本
  await paste(page, async dt => { dt.setData('text/plain', '你好 rich'); dt.setData('text/html', '<b>你好</b> rich'); });
  let [ok, s] = await waitRemote(s => s.includes('text 你好 rich') && s.includes('<b>你好</b> rich'));
  check('本机→远端 富文本', ok, s);

  // 1b) 真按 Ctrl+V：焦点先移到隐藏输入框接住粘贴（Safari/App 只在可编辑元素上粘贴），之后还给画面
  try {
    await page.evaluate(() => navigator.clipboard.writeText('真按键粘贴'));
    await page.locator('#cv').click({ position: { x: 50, y: 50 } });
    await page.keyboard.press('Control+V');
    [ok, s] = await waitRemote(s => s.includes('text 真按键粘贴'));
    const back = await page.evaluate(() => document.activeElement === cv);
    check('本机→远端 真按 Ctrl+V', ok && back, s + ' focus=' + back);
  } catch (e) { check('本机→远端 真按 Ctrl+V', false, String(e).split('\n')[0]); }

  // 2) 本机 → 远端：图片（粘贴截图）
  await paste(page, async dt => {
    const c = document.createElement('canvas'); c.width = 37; c.height = 21;
    const g = c.getContext('2d'); g.fillStyle = '#ff0000'; g.fillRect(0, 0, 37, 21);
    const blob = await new Promise(r => c.toBlob(r, 'image/png'));
    dt.items.add(new File([blob], 'image.png', { type: 'image/png' }));
  });
  [ok, s] = await waitRemote(s => /image 37x21 /.test(s));
  check('本机→远端 图片', ok, s);

  // 3) 本机 → 远端：文件（访达/资源管理器里复制两个文件，文字是文件名）
  await paste(page, async dt => {
    dt.items.add(new File(['第一个文件'], '甲.txt', { type: 'text/plain' }));
    dt.items.add(new File([new Uint8Array(300000).fill(7)], 'b.bin'));
    dt.setData('text/plain', '甲.txt');
  });
  [ok, s] = await waitRemote(s => s.includes('files [') && s.includes('甲.txt') && s.includes('b.bin'), 15000);
  let paths = ok ? [...s.matchAll(/"([^"]+)"/g)].map(m => m[1]) : [];
  ok = ok && paths.length === 2 && paths.every(p => p.includes('rdesk-clip'))
    && fs.readFileSync(paths.find(p => p.endsWith('甲.txt')), 'utf8') === '第一个文件'
    && fs.statSync(paths.find(p => p.endsWith('b.bin'))).size === 300000;
  check('本机→远端 文件', ok, s);

  // 4) 远端 → 本机：富文本（自动写进本机剪贴板）
  remoteSet('set-html', '远端 rich', '<i>远端</i> rich');
  try {
    await page.waitForFunction(() => remoteClip.html === '<i>远端</i> rich' && remoteClip.text === '远端 rich', null, { timeout: 8000 });
    await page.bringToFront();
    const local = await page.evaluate(async () => {
      const it = (await navigator.clipboard.read())[0];
      return { types: it.types, html: it.types.includes('text/html') ? await (await it.getType('text/html')).text() : '' };
    });
    check('远端→本机 富文本', local.html.includes('<i>远端</i> rich'), JSON.stringify(local));
  } catch (e) { check('远端→本机 富文本', false, String(e).split('\n')[0]); }

  // 5) 远端 → 本机：图片
  remoteSet('set-image', '40', '30');
  try {
    await page.waitForFunction(() => remoteClip.image && document.getElementById('clipImg').naturalWidth === 40, null, { timeout: 8000 });
    const types = await page.evaluate(async () => (await navigator.clipboard.read())[0].types);
    check('远端→本机 图片', types.includes('image/png'), JSON.stringify(types));
  } catch (e) { check('远端→本机 图片', false, String(e).split('\n')[0]); }

  // 6) 远端 → 本机：文件（列在剪贴板面板里，点下载）
  // 下载文件名用 ASCII：无头 Chromium 对 blob 下载的中文文件名给出 "download"（真浏览器正常）
  const f = `${T}/remote-file.txt`; fs.writeFileSync(f, '来自远端');
  remoteSet('set-files', f);
  try {
    await page.waitForFunction(() => remoteClip.files && remoteClip.files.length === 1, null, { timeout: 8000 });
    await page.click('#clipBtn');
    const [dl] = await Promise.all([page.waitForEvent('download', { timeout: 10000 }), page.click('#clipFiles button[data-i="0"]')]);
    const got = fs.readFileSync(await dl.path(), 'utf8');
    check('远端→本机 文件', dl.suggestedFilename() === 'remote-file.txt' && got === '来自远端', dl.suggestedFilename() + ' ' + got);
  } catch (e) { check('远端→本机 文件', false, String(e).split('\n')[0]); }

  // 7) 面板“文件 / 图片…”按钮：选文件放进远端剪贴板（不粘贴）
  try {
    await page.click('#clipBtn');
    await page.setInputFiles('#clipFile', { name: 'pick.txt', mimeType: 'text/plain', buffer: Buffer.from('picked') });
    [ok, s] = await waitRemote(s => s.includes('files [') && s.includes('pick.txt'), 10000);
    check('面板选文件到远端剪贴板', ok, s);
  } catch (e) { check('面板选文件到远端剪贴板', false, String(e).split('\n')[0]); }

  // 8) 桌面 App（UA 带 rdesk-clip/1）里的 http 页面：用不了 Clipboard API，远端文字经 https://rdesk.app/clip#… 交给 App 写；
  //    关掉“自动同步”开关后不再写。把 isSecureContext 改成 false 模拟 http 不安全上下文
  {
    const appBase = base;
    const actx = await browser.newContext({ userAgent: 'Mozilla/5.0 AppleWebKit/605.1.15 Safari/605.1.15 rdesk-clip/1 ' });
    await actx.addInitScript(() => Object.defineProperty(window, 'isSecureContext', { get: () => false }));
    const ap = await actx.newPage();
    const navs = [];
    await ap.route('https://rdesk.app/**', r => { navs.push(r.request().url()); r.fulfill({ status: 204 }); });   // 204：不离开页面，与 App 拦截导航效果相同
    try {
      await ap.goto(appBase + '/login.html');
      await ap.fill('#u', 'admin'); await ap.fill('#p', 'pw'); await ap.click('#b');
      await ap.waitForURL(appBase + '/');
      await ap.goto(appBase + '/?jpeg');
      await ap.click('button[data-k="desktop"]');
      await ap.waitForFunction(() => jpegFrames >= 2 && !window.isSecureContext, null, { timeout: 20000 });
      await sleep(1500);
      remoteSet('set-html', 'App 同步 ok', '<b>App</b>');
      await ap.waitForFunction(() => remoteClip.text === 'App 同步 ok', null, { timeout: 8000 });
      await sleep(500);
      // 请求地址里没有 # 片段（文字在片段里，App 侧由单元测试覆盖解码）
      const ok1 = navs.length === 1 && navs[0] === 'https://rdesk.app/clip';
      await ap.evaluate(() => { const c = document.getElementById('clipAuto'); c.checked = false; c.onchange(); });
      navs.length = 0;
      remoteSet('set-html', '开关关闭', '<i>x</i>');
      await ap.waitForFunction(() => remoteClip.text === '开关关闭', null, { timeout: 8000 });
      await sleep(500);
      check('桌面 App 经 rdesk.app/clip 写本机剪贴板、开关可关', ok1 && navs.length === 0, JSON.stringify(navs));
    } catch (e) { check('桌面 App 经 rdesk.app/clip 写本机剪贴板、开关可关', false, String(e).split('\n')[0]); }
    await actx.close();
  }

  holders.forEach(p => p.kill());
  await browser.close();
  console.log(results.join('\n'));
  process.exit(results.some(r => r.startsWith('FAIL')) ? 1 : 0);
})().catch(e => { console.error(e); process.exit(1); });
