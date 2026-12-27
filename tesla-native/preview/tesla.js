/* 特斯拉自己的界面，只是示意：布局照 Model 3/Y 的横屏，图形都是自己画的。返回一整张 1920×1200 的图。 */
function tesla({gear='P',brake=false,blind=false,dark=true,speed=62,time='14:12'}={}){
  const c=dark?{panel:'#17191c',far:'#202327',ink:'#eceff2',soft:'#868e97',faint:'#ffffff14',line:'#4a525b',land:'#1d2126',block:'#23282e',road:'#30363e',main:'#454d57',park:'#1b2a23',water:'#162534',dock:'#0b0c0e',bar:'#121417',shell:['#5b6470','#aeb6bf','#dfe4e8'],edge:'#ffffff66',glass:['#0c0f12','#2a3037'],shade:.55}
    :{panel:'#fbfbfc',far:'#eceef0',ink:'#17191c',soft:'#78808a',faint:'#0000000d',line:'#c3c8ce',land:'#eceef0',block:'#e3e6e9',road:'#ffffff',main:'#f6e6bd',park:'#d5e9d6',water:'#c2dcef',dock:'#f3f4f6',bar:'#f8f9fa',shell:['#9aa3ad','#e4e8eb','#ffffff'],edge:'#ffffff',glass:['#171b20','#444c55'],shade:.22};
  let seed=11;const chance=()=>{seed=seed+0x6D2B79F5|0;let t=Math.imul(seed^seed>>>15,1|seed);t=t+Math.imul(t^t>>>7,61|t)^t;return((t^t>>>14)>>>0)/4294967296};
  const text=(x,y,size,s,more='')=>`<text x="${x}" y="${y}" font-size="${size}" ${more}>${s}</text>`;

  /* 地图：歪一点的路网、绿地和河 */
  const at=[];for(let i=0;i<=11;i++){at.push([]);for(let j=0;j<=11;j++)at[i].push([-260+i*158+(chance()-.5)*62,-240+j*146+(chance()-.5)*58])}
  let small='',wide='',blocks='';
  for(let i=0;i<11;i++)for(let j=0;j<11;j++){
    const [a,b,d]=[at[i][j],at[i+1][j],at[i][j+1]],put=(p,q,big)=>{const s=`M${p.map(Math.round)}L${q.map(Math.round)}`;big?wide+=s:small+=s};
    if(j%4===2||chance()>.2)put(a,b,j%4===2);if(i%5===3||chance()>.2)put(a,d,i%5===3);
    for(let k=0;k<3;k++)blocks+=`<rect x="${Math.round(a[0]+24+k*42)}" y="${Math.round(a[1]+28+chance()*46)}" width="${Math.round(22+chance()*14)}" height="${Math.round(20+chance()*36)}" rx="3"/>`;
  }
  const map=`<g clip-path="url(#right)"><rect x="740" width="1180" height="1100" fill="${c.land}"/><g transform="translate(740) rotate(-13 590 550)">
    <path fill="${c.park}" d="M${at[2][2]}L${at[4][2]}L${at[4][4]}L${at[2][4]}Z"/><path fill="${c.water}" d="M700 1400C720 1080 860 900 1100 840S1420 700 1500 560V1400Z"/><g fill="${c.block}">${blocks}</g>
    <path fill="none" stroke="${c.road}" stroke-width="11" stroke-linecap="round" d="${small}"/><path fill="none" stroke="${c.main}" stroke-width="22" stroke-linecap="round" d="${wide}"/></g>
    <g transform="translate(1330 640)"><circle r="46" fill="#3e7bfa" opacity=".18"/><path fill="#3e7bfa" stroke="#fff" stroke-width="4" stroke-linejoin="round" d="M0-24L18 20L0 10L-18 20Z"/></g>
    <rect x="776" y="84" width="330" height="68" rx="34" fill="${c.bar}"/><circle cx="816" cy="116" r="10" fill="none" stroke="${c.soft}" stroke-width="4"/><path d="M823 124L832 133" stroke="${c.soft}" stroke-width="4" stroke-linecap="round"/>${text(850,128,28,'导航',`fill="${c.soft}"`)}
    <rect x="740" width="1180" height="96" fill="url(#top)"/></g>`;

  /* 左边：停着时是车的俯视图，开着时是路 */
  const shell=`<linearGradient id="shell"><stop stop-color="${c.shell[0]}"/><stop offset=".22" stop-color="${c.shell[1]}"/><stop offset=".5" stop-color="${c.shell[2]}"/><stop offset=".78" stop-color="${c.shell[1]}"/><stop offset="1" stop-color="${c.shell[0]}"/></linearGradient>`;
  const above=`<g transform="translate(370 606)"><ellipse rx="150" ry="296" cy="10" fill="#000" opacity="${c.shade}" filter="url(#soft)"/>
    <g fill="#0d0f11"><rect x="-124" y="-196" width="18" height="88" rx="8"/><rect x="106" y="-196" width="18" height="88" rx="8"/><rect x="-124" y="116" width="18" height="92" rx="8"/><rect x="106" y="116" width="18" height="92" rx="8"/></g>
    <path fill="${c.shell[1]}" d="M-112-74L-142-66C-148-64-148-54-141-54L-112-56ZM112-74L142-66C148-64 148-54 141-54L112-56Z"/>
    <path fill="url(#shell)" stroke="${c.edge}" stroke-width="2" d="M0-282C58-282 94-270 106-232C116-196 117-120 117-20V150C117 222 113 262 92 274C66 285 34 288 0 288S-66 285-92 274C-113 262-117 222-117 150V-20C-117-120-116-196-106-232C-94-270-58-282 0-282Z"/>
    <path fill="none" stroke="#000" stroke-opacity=".16" stroke-width="3" d="M-86-256C-74-196-80-150-92-112M86-256C74-196 80-150 92-112M-88 236C-40 250 40 250 88 236"/>
    <path fill="url(#glass)" d="M0-126C46-126 78-118 95-104L82-36C86 40 86 96 80 150L84 214C58 226 30 230 0 230S-58 226-84 214L-80 150C-86 96-86 40-82-36L-95-104C-78-118-46-126 0-126Z"/>
    <path fill="none" stroke="#fff" stroke-opacity=".13" stroke-width="3" d="M-80-34C-40-46 40-46 80-34M-80 152C-40 162 40 162 80 152"/>
    <path fill="#fff" fill-opacity=".9" d="M-100-240C-94-258-80-268-62-272L-66-262C-80-257-90-248-95-234ZM100-240C94-258 80-268 62-272L66-262C80-257 90-248 95-234Z"/><path fill="#e8443c" d="M-106 254C-98 268-80 277-56 281L-58 272C-76 269-92 262-102 246ZM106 254C98 268 80 277 56 281L58 272C76 269 92 262 102 246Z"/></g>
    <g fill="${c.soft}" text-anchor="middle">${text(370,240,26,'前备箱')}${text(370,274,26,'打开',`font-weight="600" fill="${c.ink}"`)}${text(370,966,26,'后备箱')}${text(370,1000,26,'打开',`font-weight="600" fill="${c.ink}"`)}</g>
    <path d="M196 792L178 824H194L186 852L210 814H194Z" fill="${c.soft}"/>`;
  const rear=(x,y,k,other)=>`<g transform="translate(${x} ${y}) scale(${k})" ${other?'opacity=".55"':''}><ellipse cy="116" rx="176" ry="20" fill="#000" opacity="${c.shade}" filter="url(#soft)"/>
    <g fill="#0b0d0f"><rect x="-142" y="78" width="46" height="46" rx="12"/><rect x="96" y="78" width="46" height="46" rx="12"/></g>
    <path fill="url(#${other?'grey':'back'})" d="M-150 54C-152 18-140-6-118-20L-86-84C-78-101-60-109-36-111C-12-113 12-113 36-111C60-109 78-101 86-84L118-20C140-6 152 18 150 54V88C150 102 142 108 128 108H-128C-142 108-150 102-150 88Z"/>
    <path fill="url(#glass)" d="M-94-26L-69-79C-63-91-49-97-31-98C-10-100 10-100 31-98C49-97 63-91 69-79L94-26C42-15-42-15-94-26Z"/><path fill="none" stroke="${c.edge}" stroke-width="3" d="M-120-16C-60-3 60-3 120-16"/>
    <path fill="#000" fill-opacity=".5" d="M-122 72H122L106 104C104 107 100 108 96 108H-96C-100 108-104 107-106 104Z"/><rect x="-36" y="34" width="72" height="24" rx="5" fill="#000" opacity=".28"/>
    ${other?'':`<g fill="#ff3f36"><path d="M-147 30C-147 12-138 3-122 3L-82 9C-78 10-78 16-82 17L-118 18C-128 18-132 24-132 34V44H-147Z"/><path d="M147 30C147 12 138 3 122 3L82 9C78 10 78 16 82 17L118 18C128 18 132 24 132 34V44H147Z"/></g>`}</g>`;
  const moving=gear!=='P',lane=gear==='D'?'stroke-dasharray="64 84"':'';
  const road=`<path fill="url(#road)" d="M284 330L-40 1100H780L456 330Z"/><g class="${gear==='D'?'go':''}" fill="none" stroke="${c.line}" stroke-width="8"><path ${lane} d="M330 350L156 1100"/><path ${lane} d="M410 350L584 1100"/></g>
    ${gear==='D'?rear(268,470,.3,true)+rear(384,404,.2,true):''}${rear(370,820,1.06)}`;
  const drive=`<g clip-path="url(#left)"><rect width="740" height="1100" fill="url(#panel)"/>${moving?road:above}
    ${gear==='D'?text(370,212,132,speed,`font-weight="500" text-anchor="middle" fill="${c.ink}"`)+text(370,256,28,'km/h',`text-anchor="middle" fill="${c.soft}"`):''}
    ${['P','R','N','D'].map((g,i)=>text(40+i*38,46,30,g,`font-weight="${g===gear?700:400}" fill="${g===gear?c.ink:c.soft}"`)).join('')}
    ${text(690,46,28,'72%',`text-anchor="end" fill="${c.ink}"`)}<rect x="570" y="24" width="46" height="24" rx="6" fill="none" stroke="${c.soft}" stroke-width="3"/><rect x="575" y="29" width="25" height="14" rx="2" fill="${c.ink}"/><path d="M620 32V40" stroke="${c.soft}" stroke-width="4" stroke-linecap="round"/></g>`;

  /* 顶上的状态和底下的一排 */
  const status=`<g fill="${c.ink}">${text(1880,46,28,time,'text-anchor="end" font-weight="600"')}${text(1768,46,28,'18°C','text-anchor="end"')}</g><g fill="none" stroke="${c.ink}" stroke-width="3.5" stroke-linecap="round"><path d="M1640 30C1650 21 1666 21 1676 30M1646 37C1653 31 1663 31 1670 37"/><path d="M1658 45V45.1" stroke-width="7"/></g><g fill="${c.ink}"><rect x="1590" y="38" width="6" height="10" rx="2"/><rect x="1600" y="32" width="6" height="16" rx="2"/><rect x="1610" y="26" width="6" height="22" rx="2"/></g>
    <g fill="none" stroke="${c.ink}" stroke-width="3.5" stroke-linecap="round"><rect x="776" y="33" width="22" height="17" rx="4"/><path d="M780 32V28C780 20 794 20 794 28"/></g>`;
  const icon=(x,d)=>`<g transform="translate(${x} 1150)" fill="none" stroke="${c.ink}" stroke-width="4.5" stroke-linecap="round" stroke-linejoin="round">${d}</g>`;
  const dock=`<rect y="1100" width="1920" height="100" fill="${c.dock}"/>
    ${icon(72,'<path d="M-30 12V-1C-30-6-27-9-22-10L-14-22C-12-25-9-26-6-26H8C12-26 15-24 17-21L24-10C29-9 32-6 32-1V12C32 14 31 15 29 15H-27C-29 15-30 14-30 12Z"/><path d="M-20-10H22"/><circle cx="-16" cy="15" r="6.5"/><circle cx="18" cy="15" r="6.5"/>')}
    ${icon(224,'<path d="M-72-8L-80 0L-72 8M72-8L80 0L72 8"/>')}${text(224,1164,38,'22.0',`text-anchor="middle" fill="${c.ink}"`)}
    ${icon(744,'<path d="M-20-16C-14-24-8-22-6-16L-3-8C-2-5-5-2-8 0C-5 7 0 12 7 15C9 12 12 9 15 10L23 13C29 15 31 21 23 27C8 32-26 0-20-16Z" transform="translate(-1 -3)"/>')}
    ${icon(856,'<path d="M-10 16V-18L18-24V10"/><circle cx="-17" cy="16" r="7"/><circle cx="11" cy="10" r="7"/>')}
    ${icon(1064,'<rect x="-26" y="-20" width="52" height="38" rx="7"/><path d="M-6-9L8-1L-6 7Z"/>')}
    ${icon(1176,'<path d="M-16 0V.1M0 0V.1M16 0V.1" stroke-width="10"/>')}
    ${icon(1696,'<path d="M-72-8L-80 0L-72 8M72-8L80 0L72 8M-20-7H-11L1-17V17L-11 7H-20Z"/><path d="M11-8C15-3 15 3 11 8M19-15C27-6 27 6 19 15"/>')}`;
  const guide=(y,w,stroke)=>`<path d="M${1330-w} ${y}H${1330+w}" stroke="${stroke}"/>`;
  const behind=`<rect x="740" width="1180" height="1100" fill="url(#yard)"/><g stroke="#e8ebee" stroke-width="10" opacity=".6"><path d="M1240 380L900 1100M1420 380L1760 1100"/></g><g fill="none" stroke-width="8" stroke-linecap="round"><path stroke="#34c77b" d="M1186 590L1046 960M1474 590L1614 960"/>${guide(590,144,'#34c77b')}${guide(760,209,'#f0c43a')}${guide(960,284,'#e5484d')}</g>${text(1330,520,34,'倒车影像','text-anchor="middle" fill="#fff" fill-opacity=".85"')}`;
  const side=blind?`<g><rect x="19" y="560" width="701" height="500" rx="22" fill="url(#yard)"/><rect x="22" y="563" width="695" height="494" rx="20" fill="none" stroke="#e5484d" stroke-width="6"/>${text(370,826,34,'左侧盲区画面','text-anchor="middle" fill="#fff" fill-opacity=".85"')}</g>`:'';
  /* 没有换挡拨杆的车：踩下刹车才出现，往上滑前进，往下滑倒车 */
  const gears=brake?`<g transform="translate(74 580)"><rect x="-54" y="-260" width="108" height="520" rx="54" fill="${c.bar}" stroke="${c.soft}" stroke-width="3"/>
    <g text-anchor="middle" font-weight="600" fill="${c.ink}">${text(0,-184,44,'D')}${text(0,216,44,'R')}</g>
    <path fill="none" stroke="${c.soft}" stroke-width="6" stroke-linecap="round" stroke-linejoin="round" d="M-16-130L0-146L16-130M-16-102L0-118L16-102M-16 102L0 118L16 102M-16 130L0 146L16 130"/>
    <rect x="-25" y="-52" width="50" height="104" rx="20" fill="${c.ink}"/><path fill="${c.bar}" d="M-17-14C-8-20 8-20 17-14L14 2H-14ZM-14 26H14L16 36C8 40-8 40-16 36Z"/></g>`:'';
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1920 1200" width="1920" height="1200" font-family="-apple-system,'PingFang SC','Microsoft YaHei',sans-serif"><defs>
    <clipPath id="left"><rect width="740" height="1100"/></clipPath><clipPath id="right"><rect x="740" width="1180" height="1100"/></clipPath>${shell}
    <linearGradient id="panel" x2="0" y2="1"><stop stop-color="${c.panel}"/><stop offset="1" stop-color="${c.far}"/></linearGradient><linearGradient id="road" x2="0" y2="1"><stop stop-color="${c.road}" stop-opacity="0"/><stop offset=".5" stop-color="${c.road}" stop-opacity="${dark?.7:1}"/></linearGradient>
    <linearGradient id="top" x2="0" y2="1"><stop offset=".58" stop-color="${c.bar}"/><stop offset="1" stop-color="${c.bar}" stop-opacity="0"/></linearGradient><linearGradient id="glass" x2="0" y2="1"><stop stop-color="${c.glass[1]}"/><stop offset=".5" stop-color="${c.glass[0]}"/><stop offset="1" stop-color="${c.glass[1]}"/></linearGradient>
    <linearGradient id="back" x2="0" y2="1"><stop stop-color="${c.shell[1]}"/><stop offset=".45" stop-color="${c.shell[2]}"/><stop offset="1" stop-color="${c.shell[0]}"/></linearGradient><linearGradient id="grey" x2="0" y2="1"><stop stop-color="${c.soft}"/><stop offset="1" stop-color="${c.line}"/></linearGradient>
    <linearGradient id="yard" x2="0" y2="1"><stop stop-color="#8b959e"/><stop offset=".3" stop-color="#59626a"/><stop offset=".31" stop-color="#747c83"/><stop offset="1" stop-color="#3c4349"/></linearGradient><filter id="soft" x="-40%" y="-40%" width="180%" height="180%"><feGaussianBlur stdDeviation="14"/></filter></defs>
    ${gear==='R'?behind:map}${drive}${gear==='R'?'':status}${side}${gears}${dock}</svg>`;
}
