// 实时版：装进车里的程序，接上手机，从头到尾走一遍。约 40 秒。
// 先运行 node preview/live/live.mjs --no-open。不写手机地址就用联调里的假手机；要接装着 EVUI 的手机，写上它的地址：
//   node tests/preview/live.mjs [手机地址]
import {execFileSync} from 'node:child_process';
import http from 'node:http';
import {fileURLToPath} from 'node:url';
import {open, wait} from './chrome.mjs';
const docker = (...a) => execFileSync('docker', a, {encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore']}).trim(), FAKE = 'evui-fake-phone';
const hangUp = () => {try {docker('rm', '-f', FAKE)} catch {}};
let phone = process.argv[2];
if (!phone) {
  hangUp(); docker('run', '-d', '--rm', '--name', FAKE, '--platform', 'linux/amd64', '-v', fileURLToPath(new URL('../../../evui-core/target/x86_64-unknown-linux-musl/release/examples', import.meta.url)) + ':/bench:ro', 'local/evui-tesla-bench:2', 'bash', '-c',
    'ffmpeg -v error -f lavfi -i testsrc2=size=1920x1040:rate=30,format=yuv420p -t 4 -c:v libx264 -profile:v baseline -preset ultrafast -x264-params aud=1:keyint=60 -f h264 /tmp/v.h264; sleep infinity | /bench/fake_phone /tmp/v.h264 1920 1040');
  phone = docker('inspect', '-f', '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}', FAKE); process.on('exit', hangUp);
  for (let i = 0; i < 40 && !await fetch(`http://${phone}:8786/api/discovery`, {signal: AbortSignal.timeout(500)}).then((r) => r.ok, () => false); i++) await wait(500);
}
const HOST = '127.0.0.1:8977', PLAYING = 'program?.page?.body==="正在投屏"';
const p = await open({port: 9790, url: `http://${HOST}/`, ready: 'typeof frames!=="undefined"&&frames>0', stage: '#screen'}), {ok, ev, tap, drag} = p;
const until = async (e, ms = 10e3) => {for (const t = Date.now(); Date.now() - t < ms; await wait(100)) if (await ev(e)) return true; return false};
const set = (k, v) => ev(`[...document.querySelectorAll('[data-set]')].find((b)=>b.dataset.set===JSON.stringify(['${k}',${JSON.stringify(v)}])).click()`);
const join = (ip) => ev(`document.querySelector('#ip').value='${ip}';document.querySelector('#by-hand form').requestSubmit()`);
// 这一块露出来的是不是车自己的画面：和示意图逐点比
await ev(`window.bare=async(x,y,w,h)=>{const c=document.createElement('canvas'),t=c.getContext('2d'),img=new Image;c.width=1920;c.height=1200;img.src='data:image/svg+xml;charset=utf-8,'+encodeURIComponent(tesla({...car,time:shown}));await img.decode();t.drawImage(img,0,0);
  const a=pen.getImageData(x,y,w,h).data,b=t.getImageData(x,y,w,h).data;let d=0;for(let i=0;i<a.length;i+=4)d+=Math.abs(a[i]-b[i])+Math.abs(a[i+1]-b[i+1])+Math.abs(a[i+2]-b[i+2]);return d/(w*h*3)<4};
  window.look=(x,y,w,h)=>{const a=pen.getImageData(x,y,w,h).data;let s=0;for(let i=0;i<a.length;i+=4)s+=a[i]+2*a[i+1]+3*a[i+2];return s/(w*h)}`);
const LEFT = 'bare(100,200,500,600)', RIGHT = 'bare(800,200,900,600)', ALL = 'bare(0,150,1920,900)', MENU = 'look(1070,430,30,80)';

await set('dark', true); await ev('post("/leave")'); await wait(1500);
await ok('没选手机时只有车自己的画面', await until(ALL));
const filming = () => {try {return +docker('exec', 'evui-live', 'pgrep', '-c', 'ffmpeg')} catch {return 0}}, look = (away) => ev(`NAP=200;away_=${away};Object.defineProperty(document,'hidden',{configurable:true,get:()=>away_});document.dispatchEvent(new Event('visibilitychange'))`);
await ok('看着的时候才截屏', filming(), 1); await look(true); await wait(4500); await ok('网页不在眼前就不截屏', filming(), 0);
await ev('window.before_=frames'); await look(false); await ok('回到眼前马上有画面', await until('frames>before_', 4e3)); await ok('还是只有一份在截屏', filming(), 1);
await join('8.8.8.8'); await ok('不是局域网的地址不连，并说明', await until('/没有 EVUI 应答/.test(document.querySelector("#wrong").textContent)'));
await join(phone); await ok('连上手机', await until(PLAYING, 40e3)); await wait(1500);
await ok('网页说出手机的名字', '/的实时画面/.test(document.querySelector("#say p").textContent)');
// 只点 EVUI 自己的把手和菜单，不碰手机里的东西。把手贴着窗口左边，半屏时在 x=754，全屏时在 x=14；菜单各格的中心离窗口左边 108、252、396、550
const open_ = `Math.abs(${MENU}-203)<12`, HOLD = 754, ROW = 460; // 203：菜单的底色
await drag(14, 484, 214); await ok('先拖成半屏', await until(LEFT)); // 上次停在哪一档，程序会记住
await tap(HOLD, 484, 300); await ok('点把手打开菜单', await until(open_, 4e3)); await tap(HOLD, 484, 300); await ok('再点一下收起菜单', await until(`!(${open_})`, 4e3));
await tap(HOLD, 484, 600); await tap(740 + 108, ROW, 2500); await ok('全屏时盖住车的画面', LEFT, false);
await drag(14, 484, 214); await ok('拖成半屏，左边留给车', await until(LEFT)); await ok('右边还是手机', RIGHT, false);
await set('gear', 'D'); await wait(1500); await ok('行驶时左边是路况', await until(LEFT)); await ok('行驶时投屏还在右边', RIGHT, false);
await set('gear', 'R'); await ok('挂倒挡，投屏整个让开', await until(ALL, 5e3));
await set('gear', 'P'); await wait(1500); await ok('回 P 挡，投屏回来', await until(`${RIGHT}.then((b)=>!b)`));
await tap(HOLD, 484, 600); await tap(740 + 108, ROW, 1500); await ok('又变全屏', LEFT, false);
await set('brake', true); await ok('踩下刹车，左边的换挡条露出来', await until(`bare(20,320,108,520).then(async(b)=>b&&await ${LEFT})`, 5e3)); await ok('投屏还在右边', RIGHT, false);
await set('brake', false); await ok('松开 5 秒后恢复全屏', await until(`${LEFT}.then((b)=>!b)`, 9e3)); await drag(14, 484, 214); await ok('再拖成半屏', await until(LEFT));
await set('dark', false); await tap(HOLD, 484, 300); await ok('车换成白天，菜单跟着变浅', await until('look(1070,430,30,80)>1400', 5e3)); await tap(HOLD, 484, 300); await set('dark', true); await ok('换回夜间', await until(LEFT));
await set('blind', true); await wait(1500); await ok('左侧盲区画面不被挡', await until('bare(20,640,620,400)')); await set('blind', false); await wait(1500);
await tap(HOLD, 484, 800); await tap(740 + 550, ROW, 700); await tap(740 + 550, ROW, 1500); await ok('断开以后可以再连', '/可以投屏$/.test(program.page.title)');
await ok('断开后网页告诉人怎么做', '/点“连接”开始/.test(document.querySelector("#say p").textContent)');
await tap(945, 635, 300); await ok('点屏幕里的“连接”就回来', await until(PLAYING, 20e3));
await ev('document.querySelector("#leave").click()'); await wait(1500); await ok('换一部手机，屏幕还给车', await until(ALL));

const ask = (path, headers, method = 'POST') => new Promise((done) => http.request({host: '127.0.0.1', port: 8977, path, method, headers}, (r) => {r.resume(); done(r.statusCode)}).end(method === 'POST' ? '{}' : undefined));
await ok('别的网站不能借它碰手机', [await ask('/find', {host: HOST, origin: 'https://example.com'}), await ask('/find', {host: HOST}), await ask('/state', {host: 'example.com:8977'}, 'GET'), await ask('/state', {host: HOST, 'sec-fetch-site': 'cross-site'}, 'GET')], [404, 404, 403, 403]);
const {good, bad} = await p.done(); console.log(`共通过 ${good}，失败 ${bad}`); process.exit(bad ? 1 : 0);
