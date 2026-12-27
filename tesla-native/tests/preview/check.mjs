// 像人一样操作网页：点、拖、打字、说话、断开重连、换挡，再看各种屏幕大小。
// 先运行 python3 preview/build.py，再运行 node tests/preview/check.mjs。约 25 秒，截图在 build/ui-preview/截图/。
import {open,wait} from './chrome.mjs';
const told='document.querySelector("#say p").textContent';

const groups={
  async 窗口(p,{ok,tap,drag,ev,go,glass,spot,key}){
    await ok('打开就是全屏，用真手机的录像','s.app+layout()+shown.name','navfullreal-full-nav');
    // 把手贴着窗口左边，中心在第 484 行：全屏时在 x=14，半屏时在 x=754
    await ok('手机画面顶到状态栏和底栏，没有横条','JSON.stringify([place.y,document.querySelector("#photo").offsetHeight,document.querySelector("#shot").offsetHeight])','[60,1040,1040]');
    await ok('平时只有一个小把手','JSON.stringify([drawn.edge.width,drawn.edge.height,drawn.over.width])','[28,128,0]');await glass('全屏');
    await tap(14,484);await ok('点把手开菜单','menu()');await glass('菜单');
    await tap(900,700);await ok('点画面收菜单','menu()',false);
    await tap(14,484);await tap(14,484);await ok('再点把手也收菜单','menu()',false);
    await p.down(14,484);for(const x of [30,60,84])await p.move(x,484);await ok('往右拖时把手跟手','Math.round(parseFloat(document.querySelector("#edge").style.translate))',70);await p.up(84,484);await wait(80);
    await ok('没拖够不换档','layout()','full');await ok('松手后把手归位','document.querySelector("#edge").style.translate','');
    await p.down(14,484);await p.move(2,484);await p.move(-26,484);await ok('往左拖时把手只让一点','parseFloat(document.querySelector("#edge").style.translate)',-10);await p.up(-26,484);await wait(80);
    await drag(42,430,242);await ok('按在把手旁边一点，右拖成半屏','layout()','half');await glass('换大小中');await wait(800);await glass('半屏');
    await ok('半屏贴住底栏，不露地图','place.y+place.h',1100);await ok('半屏没有录像，说明换成了截图',`shown.name==='dark-half-nav'&&/换成了模拟手机的截图/.test(${told})`);
    await drag(754,484,954);await ok('再右拖收起','s.min');await glass('收起');
    await drag(1800,544,1800,800);await ok('标签能上下移','Math.round(s.tabY)',740);await ok('拖标签不会打开','s.min');
    await tap(1850,800);await ok('点标签打开','s.min',false);await ok('回来还是半屏','layout()','half');
    await ok('把手和标签在同一行','Math.round(place.y+document.querySelector("#edge").offsetTop+64)',740);
    await drag(754,740,754,300);await ok('把手能上下挪','Math.round(s.tabY)',300);await ok('上下挪不换大小','layout()','half');await drag(754,300,754,740);
    await drag(754,740,554);await ok('左拖回全屏','layout()','full');await wait(700);
    await drag(14,740,264);await drag(754,740,954);await ok('又收起','s.min');await tap(1890,800);await ok('再打开','s.min',false);
    await tap(754,740);await key('edge',['full']);await ok('菜单里点全屏','layout()','full');
    await tap(14,740);await key('edge',['hide']);await ok('菜单里点收起','s.min');await wait(6400);await ok('6 秒后缩成窄条','drawn.full.width<60');await glass('窄条');
    const x=await ev('1920-drawn.full.width/2');await drag(x,800,x-80);await ok('窄条往左拖能打开','s.min',false);
    await tap(14,740);await ok('菜单又打开','menu()');await wait(6300);await ok('菜单 6 秒自己收','menu()',false);
  },
  async 手机(p,{ok,tap,drag,ev,go,glass,spot,key}){
    await go('随便点手机画面');await ok('能点的是模拟手机的截图','shown.name','dark-full-nav');
    await spot('/返回车机桌面/');await ok('底栏回桌面','s.app','home');await wait(100);await glass('桌面');
    await spot('/^桌面应用，Maps$/');await ok('桌面点 Maps 到导航','s.app','nav');
    await spot('/^返回上一层$/');await ok('返回上一层回桌面','s.app','home');
    await spot('/^桌面应用，YT Music$/');await ok('桌面点 YT Music','s.app','music');await glass('音乐');
    await spot('/^最近应用，Maps与YT Music$/');await ok('从底栏点组合变并排','s.app','pair');
    await spot('/返回车机桌面/');await spot('/分屏组合/');await ok('桌面打开组合','s.app','pair');
    await spot('/车屏最近任务/');await ok('最近任务','s.app','tasks');
    await spot('/全屏打开 Maps/');await ok('任务里全屏打开地图','s.app','nav');
    await spot('/Close navigation/');await ok('没截图的按钮有说明',`/没有截它的画面/.test(${told})`);
    await spot('/车屏悬浮键盘/');await ok('底栏键盘按钮能打开键盘','s.keys');await wait(120);await ok('提醒先点输入框',`/先点一个输入框/.test(${told})`);await glass('底栏键盘');
    await tap(740+80,624+86,250);await ok('没输入框时搜不了，有说明',`s.app==='nav'&&/没有打开的输入框/.test(${told})`);
    await spot('/Search along route/');await ok('放大镜打开搜索和键盘','s.app+s.keys','findtrue');await wait(150);await glass('搜索');
    const k=async(c)=>{const r=await ev(`(()=>{const q=['qwertyuiop',69,140],a=['asdfghjkl',127,228],z=['zxcvbnm',243,316],r=[q,a,z].find((x)=>x[0].includes('${c}'));return JSON.stringify([740+r[1]+r[0].indexOf('${c}')*116,624+r[2]])})()`);await tap(...JSON.parse(r),60)};
    for(const c of 'jiayouzhan')await k(c);await ok('拼音写进搜索框','document.querySelector("#typed").textContent.length>0');await glass('拼音');
    await tap(740+80,624+86,200);await ok('点候选词','s.field','加油站');await glass('候选');
    await tap(740+1080,624+428,250);await ok('点搜索后键盘收起','s.keys',false);await ok('没截图的词有说明',`/换这个词试试/.test(${told})`);
    await spot('/Search along route/');await ok('再点输入框键盘回来','s.keys');
    await p.down(740+1090,624+316);await wait(1200);await p.up(740+1090,624+316);await wait(100);await ok('长按删除清空','s.field+s.composing','');
    await tap(740+1020,624+60,200);await ok('点话筒开始听','ask({do:"keys"}).listening');await wait(1500);await glass('语音');await wait(900);await glass('听到');await wait(2300);await ok('说完就搜到充电桩','s.app','found');await glass('充电桩');
    await spot('/Clear results/');await ok('清掉结果回到导航','s.app','nav');
    await spot('/Search along route/');await tap(740+80,624+86,250);await ok('点“充电桩”直接搜到','s.app','found');
    await spot('/^返回上一层$/');await ok('结果页返回到搜索页','s.app','find');
    await spot('/^车屏设置$/');await ok('打开设置','s.app','set');await spot('/^返回$/');await ok('设置里返回','s.app','find');
    await go('半屏，左边留给车');await drag(754,484,754,900);await spot('/车屏悬浮键盘/');await ok('半屏开键盘时把手让到键盘上方','document.querySelector("#edge").offsetTop+128+8<=document.querySelector("#keys").offsetTop');await glass('把手让开键盘');await tap(740+1124,624+60);await ok('键盘收起后把手回原处','Math.round(document.querySelector("#edge").offsetTop+60+64)',900);await drag(754,900,754,484);
    await spot('/返回车机桌面/');await ok('半屏也能回桌面','s.app+layout()','homehalf');await spot('/^桌面应用，YT Music$/');await ok('半屏点 YT Music','s.app','music');await spot('/^最近应用，Maps与YT Music$/');await ok('半屏从底栏回到并排','s.app','pair');
    await p.press('[data-dark="0"]');await ok('换白天用浅色截图','shown.name','light-half-pair');await ok('说明手机深浅不跟车走',`/由手机自己定，这里换成了手机白天/.test(${told})`);await p.press('[data-dark="1"]');await ok('换夜间用深色截图','shown.name','dark-half-pair');
  },
  async 真假(p,{ok,tap,drag,ev,go,glass,spot,key}){
    const labels='[...document.querySelectorAll("#marks b")].map((b)=>b.className.trim().split(" ")[0]).join()',dim='getComputedStyle(document.querySelector("#native")).opacity<1';
    await ok('录像在放','!document.querySelector("#film").paused&&document.querySelector("#film").videoWidth',1920);
    await ok('三种都标出来了',labels,'car,evui,phone');await ok('特斯拉部分变淡',dim);
    await ok('标注不盖手机画面','[...document.querySelectorAll("#marks b")].every((b)=>{const r=b.getBoundingClientRect(),f=document.querySelector("#photo").getBoundingClientRect();return r.bottom<=f.top+1||r.top>=f.bottom})');
    await ok('特斯拉的时间和手机一致','/>23:18</.test(document.querySelector("#native").innerHTML)');
    await p.press('[data-dark="0"]');await ok('换白天时录像不变',`shown.name==='real-full-nav'&&/录像没有变/.test(${told})`);await p.press('[data-dark="1"]');
    await spot('/返回车机桌面/');await ok('回到真手机的桌面','shown.name','real-full-home');await ok('桌面不放录像','document.querySelector("#film").hidden');await glass('真手机桌面');
    await spot('/^桌面应用，抖音$/');await ok('没录到的说明白',`/录像里没有“抖音”/.test(${told})`);
    await spot('/^分屏组合，高德地图与 QQ 音乐$/');await ok('桌面点组合','shown.name','real-full-pair');await glass('真手机并排');
    await spot('/^返回上一层$/');await ok('返回上一层','shown.name','real-full-home');await spot('/^桌面应用，高德普通版$/');await ok('桌面点高德','shown.name','real-full-nav');
    await spot('/车屏悬浮键盘/');await ok('录像上也能打开键盘','s.keys');await wait(120);await ok('键盘和把手都框出来了','document.querySelectorAll("#marks i.evui").length',2);await glass('真假键盘');
    await go('手机还没连上');await ok('说明页全是 EVUI 画的',labels,'car,evui');await ok('说明二维码只是样子',`/只是样子/.test(${told})`);
    await go('收起以后');await ok('收起后标签也标了',labels,'car,evui');
    await go('手机镜像');await ok('镜像时也标出手机画面',labels,'car,evui,phone');
    await p.press('#mark');await ok('关掉标注','document.querySelector("#marks").hidden');await ok('关掉后特斯拉不变淡',dim,false);await go('停车时占满屏幕');await glass('不标真假');
    await p.press('#mark');await ok('再打开','!document.querySelector("#marks").hidden');
  },
  async 连接(p,{ok,tap,drag,ev,go,glass,spot,key}){
    await go('手机还没连上');await ok('一开始是扫码','ask({do:"page",view:page()}).title','用手机扫码连接');
    const next=()=>p.press('#say button');
    await next();await wait(100);await ok('连上热点后换成下一步','/已连上热点/.test(ask({do:"page",view:page()}).title)');await glass('连上热点');
    await next();await wait(200);await ok('正在连接','s.phase','connecting');await wait(1300);await ok('等手机确认','s.phase','approval');
    await next();await wait(100);await glass('打开画面');await wait(1200);await ok('出画面','playing()');await ok('第一次出画面，说明把手怎么用','edge().is','hint');await ok('只占一小块，不是一条','drawn.edge.width<320&&drawn.edge.height',128);await glass('第一次出画面');
    await tap(150,484);await ok('点说明打开菜单','menu()&&edge().hint','drag');await glass('第一次菜单');
    await key('edge',['ask']);await ok('断开要再确认','s.asked');await glass('确认断开');
    await key('edge',['disconnect']);await wait(100);await ok('断开后可以再连','ask({do:"page",view:page()}).title','小米 17 可以投屏');await glass('可以再连');
    await key('full',['connect']);await wait(2700);await ok('点连接就回来','playing()');await drag(14,484,214);await ok('用过把手以后不再说明','edge().is','grip');
    await go('手机上点了拒绝');await ok('收起和重新连接、返回排在一起',`drawn.full.hits.map((h)=>h[4][0]+Math.round(h[1])).join()`,'connect580,dismiss580,hide580');await key('full',['hide']);await ok('点收起','s.min');
    await go('手机上点了拒绝');await key('full',['connect']);await ok('点重新连接','s.phase','connecting');
    await go('手机太热');await key('full',['dismiss']);await ok('点知道了','s.failure','');await ok('知道了以后说下一步','ask({do:"page",view:page()}).title','小米 17 已连上');
    await go('以前连过的手机');await ok('在等认识的手机','ask({do:"page",view:page()}).title','正在等小米 17');await next();await wait(2700);await ok('认识的手机自己连上','playing()');
    await go('车机在放收音机');await key('over',['hear']);await wait(200);await glass('切声音');await wait(1300);await ok('切好了','s.sw',1);await glass('切好了');await wait(2700);await ok('提示自己消失','s.sw',-1);
    await go('EvuiOS 里的 EVUI 页面',900);
    const inside=(text)=>ev(`[...document.querySelector('#hub iframe').contentDocument.querySelectorAll('button')].find((b)=>b.textContent==='${text}')?.click()`);
    await ok('控制页写着手机名','document.querySelector("#hub iframe").contentDocument.querySelector("#title").textContent','小米 17');await ok('应用名只写一遍','/EVUI 投屏/.test(document.querySelector("#hub iframe").contentDocument.body.innerText)',false);await glass('控制页');
    await inside('断开');await wait(300);await inside('确认断开');await wait(900);await ok('控制页断开生效','s.phase','');await glass('控制页断开后');
    await inside('停止');await wait(700);await ok('停止生效','s.running',false);await ok('控制页说停了','document.querySelector("#hub iframe").contentDocument.querySelector("#title").textContent','投屏没有运行');await glass('停止');
    await inside('启动');await wait(1200);await ok('重新启动','s.running');await ok('控制页回到扫码','document.querySelector("#hub iframe").contentDocument.querySelector("#title").textContent','正在等小米 17');
    await p.press('#leave');await wait(100);await ok('返回关掉控制页','s.page',false);
  },
  async 车(p,{ok,tap,drag,ev,go,glass,spot,key}){
    await p.press('[data-gear="D"]');await wait(100);await ok('挂 D 变半屏','layout()','half');await wait(700);await tap(754,484);await ok('菜单还能开','menu()');await glass('行驶菜单');
    await ok('行驶中全屏按钮点不了','drawn.edge.hits.some((h)=>h[4][0]==="full")',false);await tap(1000,800);
    await drag(754,484,554);await ok('左拖只打开菜单说原因','menu()&&layout()==="half"');
    await p.press('[data-gear="R"]');await wait(100);await ok('挂 R 投屏让开','document.querySelector("#win").hidden');await glass('倒车');
    await p.press('#say button');await wait(100);await ok('回 P 先半屏','layout()','half');await wait(5300);await ok('5 秒后恢复全屏','layout()','full');
    await ev('s.brake=true;draw()');await ok('全屏时踩下刹车，马上让出左边','layout()+place.x','half740');await ok('换挡条没被盖住',`/>D<\\/text>/.test(document.querySelector('#native').innerHTML)`);
    await drag(754,484,554);await ok('踩着刹车往左拖，菜单说先松开','menu()&&layout()==="half"&&edge().width',3);await glass('踩刹车');
    await go('踩刹车换挡');await ok('这个场景直接是半屏','layout()','half');await p.press('#say button');await wait(100);await ok('刚松开时先不动','layout()+s.brake','halffalse');await wait(5300);await ok('松开 5 秒后恢复全屏','layout()','full');
    const light=(id,x,y)=>`document.querySelector('#${id}').getContext('2d').getImageData(${x},${y},1,1).data[1]`; // 底色有多亮
    await go('沿途找充电桩',300);await tap(14,484);await ok('夜间，键盘和菜单是深色',`${light('keys',590,470)}<60&&${light('edge',320,20)}<60`);
    await p.press('[data-dark="0"]');await wait(150);await ok('换白天，键盘和菜单跟着变浅',`${light('keys',590,470)}>190&&${light('edge',320,20)}>230`);await glass('白天键盘和菜单');await p.press('[data-dark="1"]');
    await go('手机没回应',300);await ok('停住的画面压暗','getComputedStyle(document.querySelector("#photo")).filter','brightness(0.45)');
    const middle='(()=>{const o=document.querySelector("#over");return Math.hypot(place.w/2-o.offsetLeft-o.offsetWidth/2,place.h/2-o.offsetTop-o.offsetHeight/2)<2})()';
    await ok('说明在画面中间',middle);await glass('手机没回应');await tap(14,484);await ok('开着菜单时，说明写在菜单里','drawn.over.width===0&&edge().hint','gone');await tap(14,484);
    await ev('s.half=true;draw()');await ok('半屏时也在中间',`place.w===1180&&${middle}`);await p.press('#say button');await ok('恢复后不再压暗','getComputedStyle(document.querySelector("#photo")).filter','none');
    for(const [name,want] of [['手机镜像','slim'],['打转向灯','half'],['挂倒挡','']]){await go(name);await ok(name,name==='手机镜像'?'document.querySelector("#win").className':'layout()',want)}
    await go('手机镜像');await tap(1000,600);await ok('窄条左边能点到车的地图','!menu()&&!s.min');await ok('把手在手机画面的左边','place.x+document.querySelector("#edge").offsetLeft',1452);await tap(1466,484);await glass('镜像菜单');await ok('镜像菜单写横屏可用','edge().width',2);
  },
  async 屏幕(p,{ok,ev,cmd,save}){
    const at=async()=>JSON.parse(await ev(`(()=>{const r=(q)=>document.querySelector(q).getBoundingClientRect();return JSON.stringify({top:r('.glass').top,end:r('#say').bottom,wide:document.documentElement.scrollWidth-innerWidth})})()`));
    for(const [width,height] of [[1440,789],[1512,830],[1728,1000],[1920,950],[1280,640],[1100,800],[820,1180],[390,844],[844,390]]){
      await cmd('Emulation.setDeviceMetricsOverride',{width,height,deviceScaleFactor:1,mobile:width<1000});await ev('scrollTo(0,0)');await wait(200);
      const first=await at();await save(`屏幕 ${width}×${height}`);await ok(`${width}×${height} 不用左右滚动`,first.wide<=0);
      if(height<540)continue;
      await ok(`${width}×${height} 车机屏和说明一眼看全`,first.end<=height);
      await ev('scrollTo(0,99999)');await wait(100);const last=await at();await ok(`${width}×${height} 滚到底时车机屏还在`,last.top>=0&&last.end<=height);
    }
  },
};

const results=await Promise.all(Object.entries(groups).map(async([name,run],i)=>{
  const lines=[],p=await open({port:9390+i,say:(...words)=>lines.push('  '+words.join(' ').trim())});
  const spot=async(re)=>{ // 点手机画面里叫这个名字的按钮
    const r=await p.ev(`(()=>{const e=[...document.querySelectorAll('#spots button')].find((b)=>${re}.test(b.getAttribute('aria-label')));if(!e)return '';const w=document.querySelector('#win');return JSON.stringify([w.offsetLeft+e.offsetLeft+e.offsetWidth/2,w.offsetTop+e.offsetTop+e.offsetHeight/2])})()`);
    if(!r){await p.ok(`画面里有 ${re}`,false);return}
    await p.tap(...JSON.parse(r),200);
  };
  const key=async(d,[act])=>{const r=await p.ev(`(()=>{const d=drawn.${d},h=d.hits.find((x)=>x[4][0]==='${act}');if(!h)return '';const c=document.querySelector('#${d}');return JSON.stringify([place.x+(c.offsetLeft)+h[0]+h[2]/2,place.y+c.offsetTop+h[1]+h[3]/2])})()`);if(!r)return p.ok(`${d} 里有 ${act}`,false);await p.tap(...JSON.parse(r),200)};

  try{await run(p,{...p,spot,key})}catch(e){await p.ok(`${name}没有跑完：${e.stack}`,false)}
  return {name,lines,...await p.done()};
}));
for(const {name,lines,good,bad} of results)console.log(`--- ${name}：通过 ${good}，失败 ${bad}\n${lines.join('\n')}`);
const sum=(what)=>results.reduce((n,r)=>n+r[what],0);
console.log(`共通过 ${sum('good')}，失败 ${sum('bad')}`);process.exitCode=sum('bad')?1:0;
