// 用本机 Chrome 打开做好的网页，提供点、拖、截图和核对
import {spawn} from 'node:child_process';import {mkdirSync,mkdtempSync,rmSync,writeFileSync} from 'node:fs';import {tmpdir} from 'node:os';import {fileURLToPath,pathToFileURL} from 'node:url';
const BUILD=fileURLToPath(new URL('../../build/ui-preview/',import.meta.url)),SHOTS=BUILD+'截图/',CHROME=process.env.CHROME||'/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
mkdirSync(SHOTS,{recursive:true});
export const wait=(ms)=>new Promise(r=>setTimeout(r,ms));
/** 每个窗口要用不同的 `port`。`say` 收每一行结果。默认打开做好的网页；看别的网页时给出 `url`、画好了的标志 `ready` 和车机屏的选择器 `stage`。 */
export async function open({port,say=console.log,width=1600,height=1000,scale=1,mobile=false,url=pathToFileURL(BUILD+'EVUI界面.html').href,ready='typeof rust!=="undefined"&&!!rust&&!!current',stage='#stage'}={}){
  if(await fetch(`http://127.0.0.1:${port}/json`).then(()=>true,()=>false))throw Error(`端口 ${port} 上已经有一个浏览器，先关掉它`);
  const home=mkdtempSync(tmpdir()+'/evui-preview-');
  const c=spawn(CHROME,['--headless=new',`--remote-debugging-port=${port}`,'--user-data-dir='+home,`--window-size=${width},${height}`,'--no-first-run','about:blank'],{stdio:'ignore'});process.on('exit',()=>c.kill()); // 半路出错也不留下浏览器
  let t;for(let i=0;i<80&&!t;i++){await wait(150);try{t=(await (await fetch(`http://127.0.0.1:${port}/json`)).json()).find(x=>x.type==='page')}catch{}}
  const ws=new WebSocket(t.webSocketDebuggerUrl);await new Promise(r=>ws.onopen=r);let n=0;const q=new Map(),errs=[];
  ws.onmessage=(m)=>{const d=JSON.parse(m.data);if(d.id){q.get(d.id)(d.result||d);q.delete(d.id)}else if(d.method==='Runtime.exceptionThrown')errs.push(d.params.exceptionDetails.exception?.description||d.params.exceptionDetails.text);else if(d.method==='Log.entryAdded'&&d.params.entry.level==='error')errs.push(d.params.entry.text)};
  const cmd=(method,params={})=>new Promise(r=>{q.set(++n,r);ws.send(JSON.stringify({id:n,method,params}))});
  const ev=async(e)=>{const r=await cmd('Runtime.evaluate',{expression:e,returnByValue:true,awaitPromise:true});if(r.exceptionDetails)errs.push(e.slice(0,80)+' → '+(r.exceptionDetails.exception?.description||r.exceptionDetails.text));return r.result?.value};
  await cmd('Runtime.enable');await cmd('Log.enable');await cmd('Page.enable');
  await cmd('Emulation.setDeviceMetricsOverride',{width,height,deviceScaleFactor:scale,mobile});
  await cmd('Page.navigate',{url});
  for(let i=0;i<60;i++){await wait(100);if(await ev(ready))break}
  await wait(200);
  const at=async(x,y)=>JSON.parse(await ev(`(()=>{const r=document.querySelector('${stage}').getBoundingClientRect(),k=r.width/1920;return JSON.stringify([r.left+${x}*k,r.top+${y}*k])})()`));
  const m=(type,[x,y])=>cmd('Input.dispatchMouseEvent',{type,x,y,button:'left',buttons:type==='mouseReleased'?0:1,clickCount:1});
  const tap=async(x,y,settle=130)=>{const p=await at(x,y);await m('mousePressed',p);await m('mouseReleased',p);await wait(settle)};
  const down=async(x,y)=>m('mousePressed',await at(x,y)),move=async(x,y)=>m('mouseMoved',await at(x,y)),up=async(x,y)=>m('mouseReleased',await at(x,y));
  const drag=async(x,y,x2,y2=y)=>{await down(x,y);for(let i=1;i<7;i++)await move(x+(x2-x)*i/6,y+(y2-y)*i/6);await up(x2,y2);await wait(150)};
  const save=async(f,clip)=>writeFileSync(`${SHOTS}${f}.png`,Buffer.from((await cmd('Page.captureScreenshot',{format:'png',...(clip?{clip:{...clip,scale:1}}:{})})).data,'base64'));
  const glass=async(f)=>save(f,JSON.parse(await ev(`(()=>{const r=document.querySelector('.glass').getBoundingClientRect();return JSON.stringify({x:r.left,y:r.top,width:r.width,height:r.height})})()`)));
  let bad=0,good=0;const ok=async(name,e,want=true)=>{const v=typeof e==='string'?await ev(e):e;const fine=JSON.stringify(v)===JSON.stringify(want);fine?good++:bad++;say(fine?'通过':'失败',name,fine?'':`得到 ${JSON.stringify(v)}，应为 ${JSON.stringify(want)}`)};
  const go=async(name,settle=150)=>{await ev(`document.querySelector('[data-scene="${name}"]').click()`);await wait(settle)};
  const press=(sel)=>ev(`document.querySelector('${sel}').click()`);
  const done=async()=>{errs.slice(0,4).forEach((e)=>say('网页报错',e));ws.close();c.kill();await wait(300);rmSync(home,{recursive:true,force:true});return {good,bad:bad+errs.length}};
  return {cmd,ev,tap,down,move,up,drag,save,glass,ok,go,press,done};
}
