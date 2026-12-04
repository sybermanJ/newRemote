// 用法：node scripts/e2e/input.js http://127.0.0.1:PORT（由 input.sh 调用）
const { chromium } = require('playwright');
const fs = require('fs');
const base = process.argv[2], T = process.env.E2E_TMP;
const results = [];
const check = (name, ok, extra = '') => results.push(`${ok ? 'PASS' : 'FAIL'} ${name} ${extra}`);
const waitFile = async (f, want, ms = 8000) => {
  const t = Date.now();
  while (Date.now() - t < ms) { try { const s = fs.readFileSync(f, 'utf8'); if (s.includes(want)) return s; } catch {} await new Promise(r => setTimeout(r, 200)); }
  try { return fs.readFileSync(f, 'utf8'); } catch { return '(无文件)'; }
};
// 像真人一样打字：大写字母、符号按住 Shift + 物理键（Playwright 的 keyboard.type 不会按 Shift）
const SHIFTED = { '~': 'Backquote', '!': 'Digit1', '@': 'Digit2', '#': 'Digit3', '$': 'Digit4', '%': 'Digit5', '^': 'Digit6', '&': 'Digit7', '*': 'Digit8', '(': 'Digit9', ')': 'Digit0',
  '_': 'Minus', '+': 'Equal', '{': 'BracketLeft', '}': 'BracketRight', '|': 'Backslash', ':': 'Semicolon', '"': 'Quote', '<': 'Comma', '>': 'Period', '?': 'Slash' };
const PLAIN = { '`': 'Backquote', '-': 'Minus', '=': 'Equal', '[': 'BracketLeft', ']': 'BracketRight', '\\': 'Backslash', ';': 'Semicolon', "'": 'Quote', ',': 'Comma', '.': 'Period', '/': 'Slash', ' ': 'Space' };
async function typeKeys(page, text) {
  for (const ch of text) {
    if (SHIFTED[ch]) await page.keyboard.press('Shift+' + SHIFTED[ch]);
    else if (/[A-Z]/.test(ch)) await page.keyboard.press('Shift+Key' + ch);
    else if (/[a-z]/.test(ch)) await page.keyboard.press('Key' + ch.toUpperCase());
    else if (/[0-9]/.test(ch)) await page.keyboard.press('Digit' + ch);
    else if (PLAIN[ch]) await page.keyboard.press(PLAIN[ch]);
    else throw new Error('typeKeys 不支持的字符 ' + ch);
  }
}
(async () => {
  const browser = await chromium.launch();
  const ctx = await browser.newContext({ permissions: ['clipboard-read', 'clipboard-write'] });
  const page = await ctx.newPage();
  await page.goto(base + '/login.html');
  await page.fill('#u', 'admin'); await page.fill('#p', 'pw'); await page.click('#b');
  await page.waitForURL(base + '/');
  await page.goto(base + '/?jpeg');
  await page.click('button[data-k="desktop"]');
  await page.waitForFunction(() => jpegFrames >= 2, null, { timeout: 20000 });
  const cv = page.locator('#cv');
  // 多显示器：收到两块显示器的列表，切到第 2 块（xterm 所在），画面换成该显示器
  try {
    await page.waitForFunction(() => displays.list.length === 2 && !document.getElementById('dispSel').hidden, null, { timeout: 8000 });
    await page.selectOption('#dispSel', '1');
    await page.waitForTimeout(1500);
    const n0 = await page.evaluate(() => jpegFrames);
    await page.waitForFunction(n => jpegFrames > n + 1, n0, { timeout: 8000 });
    // 第 2 块显示器上是白底 xterm，第 1 块是黑色根窗口：取画面中心像素判断
    const px = await page.evaluate(() => Array.from(ctx.getImageData(cv.width / 2, cv.height / 2, 1, 1).data));
    check('多显示器切换', px[0] > 200 && px[1] > 200 && px[2] > 200 && (await page.evaluate(() => cv.width)) === 1280, JSON.stringify(px));
  } catch (e) { check('多显示器切换', false, String(e).split('\n')[0]); }
  await cv.click({ position: { x: 300, y: 200 } });   // 点一下（指针移到 xterm 上，键盘焦点跟随指针）
  await page.waitForTimeout(500);

  // 0) 远端鼠标指针：Agent 下发 cursor 位置；本机鼠标在画面上时隐藏浏览器指针、只画一个叠加指针；
  //    本机鼠标移出画面后，叠加指针停在远端真实位置（刚才点击处）
  try {
    await page.waitForFunction(() => rc && rc.v, null, { timeout: 5000 });
    const over = await page.evaluate(() => [getComputedStyle(cv).cursor, !document.getElementById('rcur').hidden]);
    const box = await cv.boundingBox();
    await page.mouse.move(box.x + box.width + 40, box.y + 10);   // 移出画面
    await page.waitForTimeout(1500);
    const r = await page.evaluate(() => {
      const a = document.getElementById('rcur').getBoundingClientRect(), b = cv.getBoundingClientRect();
      return { hidden: document.getElementById('rcur').hidden, x: rc.x, y: rc.y, px: a.left - b.left, py: a.top - b.top, w: b.width, h: b.height };
    });
    const ok = over[0] === 'none' && over[1] && !r.hidden
      && Math.abs(r.x - 300 / r.w) < 0.01 && Math.abs(r.y - 200 / r.h) < 0.01
      && Math.abs(r.px - 300) < 3 && Math.abs(r.py - 200) < 3;
    check('远端鼠标指针', ok, JSON.stringify({ over, ...r }));
  } catch (e) { check('远端鼠标指针', false, String(e).split('\n')[0]); }
  await cv.focus();

  // 1) 物理键位：小写、Shift 组合（> _ "）、数字
  await typeKeys(page, `echo "Ab_9" > ${T}/k1`);
  await page.keyboard.press('Enter');
  const k1 = await waitFile(`${T}/k1`, 'Ab_9');
  if (process.env.SHOTS) await page.screenshot({ path: process.env.SHOTS + '/input-1.png' });
  check('键盘输入（含 Shift 组合）', k1.trim() === 'Ab_9', JSON.stringify(k1));

  // 2) 文字直接输入（中文）
  await page.click('#clipBtn');
  await page.fill('#clipText', `echo 中文输入 > ${T}/k2`);
  await page.click('#clipType');
  await cv.focus();
  await page.waitForTimeout(800);
  await page.keyboard.press('Enter');
  const k2 = await waitFile(`${T}/k2`, '中文输入');
  check('输入中文文字', k2.trim() === '中文输入', JSON.stringify(k2));

  // 3) 远端剪贴板 → 本机：xterm 用 OSC 52 写剪贴板
  await typeKeys(page, `printf '\\033]52;c;%s\\a' $(printf 'remote-clip-' | base64)`);
  await page.keyboard.press('Enter');
  try {
    await page.waitForFunction(() => remoteClip.text === 'remote-clip-', null, { timeout: 8000 });
    check('远端剪贴板同步到控制端', (await page.textContent('#clipRemote')) === 'remote-clip-');
  } catch { check('远端剪贴板同步到控制端', false, await page.evaluate(() => remoteClip.text)); }

  // 4) 本机剪贴板 → 远端：Ctrl+V 粘贴
  await page.click('#clipX');
  await page.evaluate(t => navigator.clipboard.writeText(t), `echo 粘贴ok > ${T}/k3`);
  await cv.focus();
  await page.keyboard.press('Control+V');
  await page.waitForTimeout(800);
  await page.keyboard.press('Enter');
  const k3 = await waitFile(`${T}/k3`, '粘贴ok');
  check('Ctrl+V 粘贴本机剪贴板到远端', k3.trim() === '粘贴ok', JSON.stringify(k3));

  // 5) 失焦松开按键：按住 Shift 时失焦，之后输入应为小写
  await page.keyboard.down('Shift');
  await page.evaluate(() => document.activeElement.blur());
  await page.keyboard.up('Shift');
  await cv.focus();
  await typeKeys(page, `echo low > ${T}/k4`);
  await page.keyboard.press('Enter');
  const k4 = await waitFile(`${T}/k4`, 'low');
  if (process.env.SHOTS) await page.screenshot({ path: process.env.SHOTS + '/input-5.png' });
  check('失焦后松开修饰键', k4.trim() === 'low', JSON.stringify(k4));

  // 6) 鼠标：双击选词、拖动选择（xterm 选中即写入剪贴板，经剪贴板同步回到控制端验证）
  const box = await cv.boundingBox();
  const cell = { w: box.width / 160, h: box.height / 45 };          // xterm 160×45 字符，铺满第 2 块显示器左上
  await typeKeys(page, 'clear'); await page.keyboard.press('Enter');
  await typeKeys(page, 'echo alpha beta gamma'); await page.keyboard.press('Enter');
  await page.waitForTimeout(1500);
  const at = (col, row) => ({ x: box.x + (col + 0.5) * cell.w, y: box.y + (row + 0.5) * cell.h });
  // 输出行是第 2 行（第 1 行是命令），beta 从第 7 列开始
  let p = at(7, 1);
  await page.mouse.move(p.x, p.y); await page.mouse.dblclick(p.x, p.y);
  try { await page.waitForFunction(() => remoteClip.text === 'beta', null, { timeout: 6000 }); check('鼠标双击选词', true); }
  catch { check('鼠标双击选词', false, JSON.stringify(await page.evaluate(() => remoteClip.text))); }
  await page.waitForTimeout(800);   // 避开 xterm 的多击判定时间，否则下一次按下会算成三击（选整行）
  // 拖到行尾之后：xterm 选到行末并去掉尾部空格，不依赖精确的字符宽度
  const a = at(0, 1), b = at(40, 1);
  await page.mouse.move(a.x, a.y); await page.mouse.down();
  for (let i = 1; i <= 10; i++) await page.mouse.move(a.x + (b.x - a.x) * i / 10, a.y, { steps: 1 });
  await page.mouse.up();
  try { await page.waitForFunction(() => (remoteClip.text || '').trim() === 'alpha beta gamma', null, { timeout: 6000 }); check('鼠标拖动选择', true); }
  catch { check('鼠标拖动选择', false, JSON.stringify(await page.evaluate(() => remoteClip.text))); }

  // 7) 右键、中键、滚轮：在 xterm 里运行鼠标事件记录器，检查远端收到的按钮编号与位置
  await page.click('#clipBtn'); await page.fill('#clipText', `python3 ${process.env.E2E_DIR}/mouse.py ${T}/mouse.log`);
  await page.click('#clipType'); await page.click('#clipX');
  await cv.focus(); await page.keyboard.press('Enter');
  await page.waitForTimeout(1500);
  p = at(20, 10);
  await page.mouse.move(p.x, p.y);
  await page.mouse.click(p.x, p.y, { button: 'right' });
  const p2 = at(40, 20);
  await page.mouse.click(p2.x, p2.y, { button: 'middle' });
  await page.mouse.move(p.x, p.y);
  await page.mouse.wheel(0, -100); await page.waitForTimeout(200);
  await page.mouse.wheel(0, 100); await page.waitForTimeout(200);
  // 触控板式的细小滚动：累计满一格才发一次
  for (let i = 0; i < 5; i++) { await page.mouse.wheel(0, 25); await page.waitForTimeout(50); }
  await page.waitForTimeout(800);
  await page.keyboard.press('KeyQ');
  const ev = (await waitFile(`${T}/mouse.log`, '65;', 3000)).trim().split('\n').filter(Boolean);
  const has = (btn, kind = 'M') => ev.some(l => l.startsWith(btn + ';') && l.endsWith(';' + kind));
  const pos = ev.find(l => l.startsWith('2;')), pos2 = ev.find(l => l.startsWith('1;'));
  check('鼠标右键', has(2) && has(2, 'm'), pos || JSON.stringify(ev));
  // 位置：中键点在右键的两倍坐标处，远端收到的行列也应约为两倍（不依赖 xterm 的字符像素大小）
  const rc = l => l.split(';').slice(1, 3).map(n => +n - 1);
  const [c1, r1] = pos ? rc(pos) : [0, 0], [c2, r2] = pos2 ? rc(pos2) : [0, 0];
  check('鼠标位置准确', c1 > 5 && Math.abs(2 * c1 - c2) <= 2 && Math.abs(2 * r1 - r2) <= 2, `右键 ${pos} 中键 ${pos2}`);
  check('鼠标中键', has(1) && has(1, 'm'));
  check('滚轮上/下', has(64) && has(65), ev.filter(l => /^6[45];/.test(l)).join(' '));
  check('细小滚动累计', ev.filter(l => l.startsWith('65;')).length === 2, `下滚 ${ev.filter(l => l.startsWith('65;')).length} 次（应为 2）`);

  await browser.close();
  console.log(results.join('\n'));
  process.exit(results.some(r => r.startsWith('FAIL')) ? 1 : 0);
})().catch(e => { console.log(results.join('\n')); console.error(e); process.exit(1); });
