#!/usr/bin/env node
// 实时版预览：不上车，在电脑里跑装进车里的那份程序，画面和操作都连着自己的手机。
// 用法：node preview/live/live.mjs，会自动打开 http://127.0.0.1:8977（只有这台电脑能打开）。
// 要先打开 OrbStack 或 Docker，并且打过包（scripts/build_linux_amd64.sh）。10 分钟没有人看就自动停止。
import {execFile, spawn} from 'node:child_process';
import {existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync} from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import {fileURLToPath} from 'node:url';
import {greet, nearby} from './phone.mjs';

const PORT = 8977, CAR = 'evui-live', IMAGE = 'local/evui-tesla-bench:2', HERE = fileURLToPath(new URL('.', import.meta.url));
const NATIVE = fileURLToPath(new URL('../../', import.meta.url)), OUT = NATIVE + 'build/live/', RUN = OUT + 'run/', STATE = OUT + 'state/';
const FAKES = fileURLToPath(new URL('../../../evui-core/target/x86_64-unknown-linux-musl/release/examples/', import.meta.url)), APP = NATIVE + 'dist/evui-tesla/';
const IDLE_MS = 10 * 60e3;
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const run = (cmd, args, ms = 20e3) => new Promise((ok, bad) => execFile(cmd, args, {timeout: ms, maxBuffer: 8e6}, (e, out, err) => e ? bad(Error(`${cmd} ${args[0]}：${(err || e.message).trim().split('\n').pop()}`)) : ok(out)));
const inside = (...args) => run('docker', ['exec', '-e', 'DISPLAY=:9', CAR, ...args]);

/* ---------- 手机 ---------- */
let phone = null; // {ip, name}
/** 容器里的程序经这两个口子连到选中的手机。 */
const relay = () => {for (const port of [8786, 8787]) net.createServer((near) => {
  if (!phone) return near.destroy();
  const far = net.connect(port, phone.ip); near.setNoDelay(); far.setNoDelay();
  near.pipe(far).pipe(near); for (const s of [near, far]) {s.on('error', () => {}); s.on('close', () => {near.destroy(); far.destroy()})}
}).on('error', (e) => give(`端口 ${port + 10000} 被占用：${e.message}`)).listen(port + 10000, '127.0.0.1')};

/* ---------- 车：挡位、刹车、昼夜，和特斯拉自己的界面（示意图，由网页画好送来） ---------- */
let car = {gear: 'P', brake: false, blind: false, dark: true};
const put = (name, what) => {writeFileSync(RUN + name + '.new', what); renameSync(RUN + name + '.new', RUN + name)};
const tellCar = () => put('car', [`VAPI_shiftState=${car.gear}`, `GUI_gearStripShowingRequest=${car.brake}`, `GUI_dayMode=${!car.dark}`, `GUI_blindspotCameraShowing=${car.blind}`, 'GUI_blindSpotCamPositions=1,1,1,1',
  'BLUETOOTH_A2DPState=Connected', `BLUETOOTH_A2DPSourceName=${(phone?.name || '手机').replace(/[\r\n=]/g, ' ')}`, 'GUI_mediaNowPlayingSource=8', 'PARROT_playerState=Stop', ''].join('\n'));
let painting = Promise.resolve();
const paint = () => painting = painting.then(() => inside('display', '-window', 'root', '/run/live/native.png')).catch(() => {});

async function start() {
  for (const [path, how] of [[APP + 'bin/evui-tesla-daemon', '先运行 scripts/build_linux_amd64.sh 打包'], [FAKES + 'fake_car', '先运行 tests/bench/run.sh，它会编译假车']]) if (!existsSync(path)) throw Error(`缺少 ${path}，${how}`);
  await run('docker', ['info', '--format', '{{.Name}}']).catch(() => {throw Error('Docker 没有打开，先打开 OrbStack 或 Docker')});
  mkdirSync(RUN, {recursive: true}); mkdirSync(STATE, {recursive: true}); for (const f of ['status.json', 'request.json', 'daemon.log']) rmSync(RUN + f, {force: true});
  await run('docker', ['rm', '-f', CAR]).catch(() => {}); tellCar();
  await run('docker', ['run', '-d', '--rm', '--init', '--name', CAR, '--platform', 'linux/amd64', '--add-host', 'phone:host-gateway', '-v', `${HERE}:/live:ro`, '-v', `${RUN}:/run/live`, '-v', `${STATE}:/state`,
    '-v', `${FAKES}:/bench:ro`, '-v', `${APP}:/app:ro`, IMAGE, 'bash', '/live/car.sh'], 60e3);
  for (let i = 0; i < 100; i++) {if (await inside('test', '-f', '/tmp/ready').then(() => true, () => false)) return; await wait(200)}
  throw Error('模拟的车没有启动起来');
}

/* ---------- 屏幕：截出来的每一帧发给网页，网页来不及就跳过。编码按块并行（slice）：按帧并行会压住最后几帧，画面停下时就看不到最新的 ---------- */
let camera = null, last = null; const viewers = new Set();
function film() {
  if (camera) return;
  camera = spawn('docker', ['exec', CAR, 'ffmpeg', '-v', 'error', '-f', 'x11grab', '-draw_mouse', '0', '-framerate', '30', '-video_size', '1920x1200', '-i', ':9', '-vf', 'mpdecimate=hi=64:lo=48:frac=0.0005', '-fps_mode', 'vfr',
    '-c:v', 'mjpeg', '-pix_fmt', 'yuvj444p', '-q:v', '4', '-threads', '4', '-thread_type', 'slice', '-flush_packets', '1', '-f', 'mpjpeg', 'pipe:1'], {stdio: ['ignore', 'pipe', 'inherit']});
  let got = Buffer.alloc(0);
  camera.stdout.on('data', (d) => {
    got = got.length ? Buffer.concat([got, d]) : d;
    for (;;) {
      const head = got.indexOf('\r\n\r\n'); if (head < 0) return;
      const size = +/content-length:\s*(\d+)/i.exec(got.subarray(0, head).toString('latin1'))?.[1], from = head + 4;
      if (!size) {got = got.subarray(from); continue}
      if (got.length < from + size) return;
      show(Buffer.from(got.subarray(from, from + size))); got = got.subarray(from + size);
    }
  });
  camera.on('exit', () => {camera = null; if (viewers.size) setTimeout(film, 500)});
}
/** 要到容器里面去停：只停外面的 docker，里面的 ffmpeg 会一直截下去。 */
const rest = () => {last = null; inside('pkill', '-x', 'ffmpeg').catch(() => {})};
const show = (frame) => {last = frame; for (const v of viewers) if (v.writableLength < 1.5e6) send(v, frame)};
const send = (v, frame) => {const size = Buffer.alloc(4); size.writeUInt32BE(frame.length); v.write(size); v.write(frame)};
function watch(req, res) {
  res.writeHead(200, {'content-type': 'application/octet-stream', 'cache-control': 'no-store'}); res.socket.setNoDelay();
  viewers.add(res); if (last) send(res, last); film();
  res.on('close', () => {viewers.delete(res); if (!viewers.size) setTimeout(() => {if (!viewers.size) rest()}, 3000)});
}

/* ---------- 触摸 ---------- */
let finger = null;
function touch(events) {
  if (!finger) {
    finger = spawn('docker', ['exec', '-i', '-e', 'DISPLAY=:9', CAR, 'xdotool', '-'], {stdio: ['pipe', 'ignore', 'inherit']}).on('exit', () => {finger = null});
    finger.stdin.on('error', () => {});
  }
  const lines = [];
  for (const [x, y, what] of events.slice(0, 200)) {
    if (!(x >= 0 && x < 1920 && y >= 0 && y < 1200)) continue;
    lines.push(`mousemove ${Math.round(x)} ${Math.min(1199, Math.round(y))}`); if (what === 'down') lines.push('mousedown 1'); if (what === 'up') lines.push('mouseup 1');
  }
  finger.stdin.write(lines.join('\n') + '\n');
}

/* ---------- 网页 ---------- */
let busy = Date.now();
const status = () => {try {return JSON.parse(readFileSync(RUN + 'status.json', 'utf8'))} catch {return null}};
const does = {
  '/find': async () => ({phones: await nearby()}),
  '/connect': async ({ip}) => {
    const found = await greet(String(ip || '').trim()); if (!found) return {error: '这个地址没有 EVUI 应答。确认手机和电脑在同一个 Wi-Fi，并且 EVUI 已经打开。'};
    phone = found; tellCar(); await run('docker', ['exec', '-d', CAR, 'bash', '/live/program.sh']); return {phone};
  },
  '/leave': async () => {phone = null; await inside('bash', '/live/program.sh', 'stop').catch(() => {}); return {}},
  '/touch': async ({events}) => {touch(events || []); return {}},
  '/car': async ({gear, brake, blind, dark, native}) => {
    if (!['P', 'R', 'N', 'D'].includes(gear)) return {error: '没有这个挡位'};
    car = {gear, brake: !!brake, blind: !!blind, dark: !!dark}; tellCar();
    if (native) {put('native.png', Buffer.from(String(native).replace(/^data:image\/png;base64,/, ''), 'base64')); await paint()}
    return {};
  },
};
const PAGE = () => readFileSync(HERE + 'live.html', 'utf8').replace('__TESLA__', () => readFileSync(HERE + '../tesla.js', 'utf8')).replace('__ICON__', () => 'data:image/svg+xml;base64,' + readFileSync(NATIVE + 'evpkg/icon.svg', 'base64'));
const server = http.createServer(async (req, res) => {
  const reply = (code, type, body) => res.writeHead(code, {'content-type': type + '; charset=utf-8', 'cache-control': 'no-store', 'x-frame-options': 'DENY'}).end(body), json = (o) => reply(200, 'application/json', JSON.stringify(o));
  // 只给这台电脑自己打开的这个网页用，别的网站不能借它碰手机
  if (![`127.0.0.1:${PORT}`, `localhost:${PORT}`].includes(req.headers.host) || !['same-origin', 'none', undefined].includes(req.headers['sec-fetch-site'])) return reply(403, 'text/plain', '只能从这台电脑打开');
  busy = Date.now();
  if (req.method === 'GET') {
    if (req.url === '/') return reply(200, 'text/html', PAGE());
    if (req.url === '/screen') return watch(req, res);
    if (req.url === '/state') return json({phone, car, program: status()});
    return reply(404, 'text/plain', '没有这一页');
  }
  if (req.method !== 'POST' || !does[req.url] || req.headers.origin !== `http://${req.headers.host}`) return reply(404, 'text/plain', '没有这个操作');
  const parts = []; let size = 0; for await (const p of req) {size += p.length; if (size > 12e6) return reply(413, 'text/plain', '太大了'); parts.push(p)}
  try {json(await does[req.url](JSON.parse(Buffer.concat(parts) || '{}')))} catch (e) {json({error: e.message})}
});

let over = false;
async function give(why) {if (over) return; over = true; if (why) console.error(why); camera?.kill(); finger?.kill(); await run('docker', ['rm', '-f', CAR]).catch(() => {}); process.exit(why ? 1 : 0)}
process.on('SIGINT', () => give()); process.on('SIGTERM', () => give());
setInterval(() => {if (!viewers.size && Date.now() - busy > IDLE_MS) {console.log('10 分钟没有人看，停止'); give()}}, 30e3);
server.on('error', (e) => give(e.message));
const URL_ = `http://127.0.0.1:${PORT}`, open = () => {if (!process.argv.includes('--no-open')) spawn('open', [URL_])};
if (await fetch(URL_ + '/state').then((r) => r.ok, () => false)) {console.log(`实时版已经开着：${URL_}`); open(); process.exit()} // 不去动正在用的那一份
relay(); await start().catch((e) => give(e.message));
server.listen(PORT, '127.0.0.1', () => {console.log(`实时版已打开：${URL_}`); open()});
