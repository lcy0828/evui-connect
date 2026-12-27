#!/bin/bash
# 整机联调：真实守护进程 + 真实上屏程序 + 模拟手机
set -u
OUT=/out; mkdir -p $OUT; BIN=/app/bin
export DISPLAY=:9
Xvfb :9 -screen 0 1920x1200x24 >/dev/null 2>&1 & sleep 2
ffmpeg -v error -f lavfi -i "testsrc2=size=1920x1040:rate=30,format=yuv420p" -t 4 -c:v libx264 -profile:v baseline -preset ultrafast -x264-params aud=1:keyint=60 -f h264 /tmp/v.h264
TEST=(-c:v libx264 -profile:v baseline -preset ultrafast -x264-params aud=1:keyint=60 -f h264)
ffmpeg -v error -f lavfi -i "testsrc2=size=1580x1392:rate=30,format=yuv420p" -t 4 "${TEST[@]}" /tmp/split.h264
# 手机镜像：手机把自己的屏幕放进 1920×1080，其余全黑。竖着、横着、横着但左边是黑的。
mirror(){ ffmpeg -v error -f lavfi -i "color=black:size=1920x1080:rate=30,format=yuv420p,$2,drawbox=x=860:y=440:w=200:h=200:color=white:t=fill" -t 4 "${TEST[@]}" /tmp/$1.h264; }
mirror up "drawbox=x=717:y=0:w=486:h=1080:color=0x406080:t=fill"; mirror side "drawbox=x=0:y=108:w=1920:h=864:color=0x406080:t=fill"; mirror dim "drawbox=x=900:y=108:w=1020:h=864:color=0x406080:t=fill"
IP=$(hostname -I | awk '{print $1}')
shot(){ import -window root $OUT/$1.png; echo "截图 $1"; }
tap(){ xdotool mousemove $1 $2; sleep .1; xdotool mousedown 1; sleep .05; xdotool mouseup 1; }
mkdir -p /run/dbus; dbus-uuidgen --ensure; printf '<busconfig><policy context="default"><allow own="com.tesla.Debug"/><allow send_destination="com.tesla.Debug"/><allow own="com.tesla.CenterDisplayDbus"/><allow send_destination="com.tesla.CenterDisplayDbus"/></policy></busconfig>' >/etc/dbus-1/system.d/fake-car.conf
dbus-daemon --system --fork
echo VAPI_shiftState=P >/tmp/car; /bench/fake_car /tmp/car & CAR=$!
# 窗口状态：IsViewable 为显示，IsUnMapped 为隐藏。
window(){ xwininfo -name EVUIView 2>/dev/null | awk '/Map State/{s=$3} /-geometry/{g=$2} END{print s, g}'; }
place(){ xwininfo -name EVUIView 2>/dev/null | awk '/Absolute upper-left Y/{print $4}'; }
# 叠在画面上的几块，只列看得见的：宽x高+左+上，都是屏幕上的位置。
pieces(){ local id; for id in $(xwininfo -name EVUIView -children 2>/dev/null | awk '/^ +0x/{print $1}'); do xwininfo -id $id 2>/dev/null | awk '/Absolute upper-left X/{x=$4} /Absolute upper-left Y/{y=$4} /Width:/{w=$2} /Height:/{h=$2} /Map State/{s=$3} END{if (s=="IsViewable") print w"x"h"+"x"+"y}'; done; }
# 左边缘这块：平时是把手，点开是菜单，第一次出画面时带一句说明。提示卡宽 780，键盘宽 1180，都不是它。
edge(){ pieces | awk -F'[x+]' '$1<=640' | tr '\n' ' ' | sed 's/ $//'; }
at_edge(){ local want="$1" what="$2" e; for _ in $(seq "${3:-60}"); do e=$(edge); case "$e" in $want) echo "通过  $what（$e）"; return;; esac; sleep .05; done; echo "失败  $what：$e，应为 $want"; }
expect(){ local want="$1" what="$2" t0=$(date +%s%N); for _ in $(seq 60); do case "$(window)" in $want*) echo "通过  $what（$(( ($(date +%s%N)-t0)/1000000 )) 毫秒）"; return;; esac; sleep .05; done; echo "失败  $what：$(window)"; }
$BIN/evui-tesla-presenter --ipc-socket /tmp/p.sock 2>$OUT/presenter.log & PRES=$!
sleep 1; expect IsUnMapped 守护进程没启动时不显示窗口; shot 0-守护进程未启动
$BIN/evui-tesla-daemon --ipc-socket /tmp/p.sock --data-dir /tmp/state --phone-ip $IP >$OUT/daemon.log 2>&1 & DAE=$!
expect "IsViewable [3-6]??x128" "第一次启动时标签说明自己在哪"; shot 1a-第一次的标签
expect_later(){ sleep 6; expect "$@"; }
expect_later "IsViewable 40x128" "6 秒后缩成窄条"; shot 1b-窄条
y0=$(place); xdotool mousemove 1900 480 mousedown 1; for d in 20 80 160 240 300; do xdotool mousemove 1902 $((480+d)); sleep .05; done; shot 1c-拖动中; xdotool mouseup 1; sleep .6
[ "$(place)" = $((y0+300)) ] && echo "通过  上下拖动标签，松手后留在原处" || echo "失败  拖动后标签在 $(place)，应在 $((y0+300))"; expect "IsViewable 40x128" "上下拖动不会打开窗口"
xdotool mousemove 1900 780 mousedown 1; for d in 100 300 600; do xdotool mousemove 1900 $((780+d)); sleep .05; done; xdotool mouseup 1; sleep .4; [ "$(place)" = 964 ] && echo "通过  拖不进底部快捷栏" || echo "失败  标签在 $(place)"
xdotool mousemove 1900 1020 mousedown 1; for d in 100 300 544; do xdotool mousemove 1900 $((1020-d)); sleep .05; done; xdotool mouseup 1; sleep .4; echo "标签回到 $(place)"
tap 1900 480; expect "IsViewable 1920x1040" "点窄条展开"; sleep 1; shot 1-引导
at_edge "28x128+0+420" "引导页上也有把手，在同一个位置"; tap 290 797; expect "IsViewable 88x128" "点收起，先显示宽标签"
mkfifo /tmp/ctl; ( exec 3<>/tmp/ctl; /bench/fake_phone /tmp/v.h264 1920 1040 /tmp/split.h264 1580 1392 /tmp/up.h264 1920 1080 mirror /tmp/side.h264 1920 1080 mirror /tmp/dim.h264 1920 1080 mirror <&3 >$OUT/phone.log 2>&1 ) & exec 4<>/tmp/ctl
for i in $(seq 60); do grep -q pair-approval-request $OUT/phone.log 2>/dev/null && break; sleep .1; done; expect "IsViewable [4-6]??x128" "收起时标签展开，提示去手机上确认"; shot 2-等待确认（收起状态）
expect "IsViewable 1920x1040" "手机允许后自动展开"; at_edge "3??x128+0+420" "第一次出画面时说明把手怎么用"; sleep 3; shot 3-投屏中
corners(){ import -window root /tmp/c.png; convert /tmp/c.png -crop "$1" +repage -colorspace gray -format '%[fx:mean]' info: ; }
top=$(corners 1900x6+10+60); bottom=$(corners 1900x6+10+1094); awk -v a=$top -v b=$bottom 'BEGIN{exit !(a>0.2 && b>0.2)}' && echo "通过  手机画面顶到车的状态栏和快捷栏，没有横条" || echo "失败  画面上下有空：$top $bottom"
xdotool mousemove 400 500 mousedown 1 mousemove 500 520 mousemove 700 600 mouseup 1; at_edge "28x128+0+420" "12 秒后只剩把手" 260; shot 4-只剩把手
# 把手贴着窗口左边，中心在第 484 行；全屏时窗口从 x=0 开始，半屏从 740 开始。菜单从它后面拉出来，各格的中心离窗口左边 108、252、396、550。
pull(){ xdotool mousemove $1 $2 mousedown 1; for k in 1 2 3 4; do xdotool mousemove $(($1+$3*k/4)) $2; sleep .03; done; xdotool mouseup 1; }
# 换大小以后手机要过一会儿才重新排好版，这期间原来的画面留在屏幕上原来的位置。画面没动时前后两张截图相差约 0.11，动过约 0.66。
before(){ import -window root /tmp/a.png; }
apart(){ import -window root /tmp/b.png; convert /tmp/a.png /tmp/b.png -crop 1060x700+800+240 +repage -metric RMSE -compare -format '%[distortion]' info:; }
far(){ awk -v d="$1" 'BEGIN{exit !(d>0.3)}'; }
stays(){ local d; sleep .2; d=$(apart); [ -n "$d" ] && ! far $d && echo "通过  $1" || echo "失败  $1：相差 $d"; }
moved(){ local d t0=$(date +%s%N) t=0; while [ $t -lt 1500 ]; do d=$(apart); t=$(( ($(date +%s%N)-t0)/1000000 )); far $d && { echo "通过  $1（$t 毫秒）"; return; }; sleep .1; done; echo "失败  $1：相差 $d"; }
echo "--- 把手与菜单"
before; pull 42 430 150; expect "IsViewable 1180x1040" "按在把手旁边一点，向右拖变半屏"; stays "手机排好版之前，画面停在屏幕上原来的位置"; shot 5-还没排好版; sleep 1.5; moved "排好版后换上新的"; shot 5a-分屏
pull 754 484 -150; expect "IsViewable 1920x1040" "半屏向左拖变全屏"; sleep 1
pull 14 484 150; expect "IsViewable 1180x1040" "再拖回半屏"; sleep .5
pull 754 484 150; expect "IsViewable 88x128" "半屏向右拖收起"; sleep .5; shot 5b-收起
pull 1876 480 -60; expect "IsViewable 1180x1040" "标签向左拖打开"; sleep 1
tap 754 484; at_edge "630x*+740+*" "点把手打开菜单"; shot 5c-菜单
tap 754 484; at_edge "28x128+740+420" "再点把手收起菜单"
tap 754 484; sleep .5; tap 848 460; expect "IsViewable 1920x1040" "菜单里点全屏"; sleep 1
tap 14 484; sleep .5; shot 5d-全屏菜单; tap 252 460; expect "IsViewable 1180x1040" "菜单里点半屏"; sleep 1.5; shot 6-半屏
xdotool mousemove 754 484 mousedown 1 mousemove 720 484; sleep .3; e=$(edge); xdotool mousemove 754 484; sleep .1; xdotool mouseup 1; [ "$e" = 28x128+730+420 ] && echo "通过  往左拖时把手只让一点，不会溜出窗口" || echo "失败  往左拖时把手在 $e"
xdotool mousemove 754 484 mousedown 1 mousemove 800 484; sleep .3; e=$(edge); xdotool mousemove 754 484; sleep .1; xdotool mouseup 1; [ "$e" = 28x128+786+420 ] && echo "通过  往右拖时把手跟着手指" || echo "失败  往右拖时把手在 $e"; at_edge "28x128+740+420" "没拖够就回到原处"
slide(){ xdotool mousemove $1 $2 mousedown 1; for k in 1 2 3 4; do xdotool mousemove $1 $(($2+$3*k/4)); sleep .03; done; xdotool mouseup 1; }
slide 754 484 300; at_edge "28x128+740+720" "上下拖把手，留在松手的地方"; sleep .3; expect "IsViewable 1180x1040" "上下拖不会换大小"; n=$(grep -c '"type":"touch"' $OUT/phone.log); tap 754 484; sleep .4; [ "$(grep -c '"type":"touch"' $OUT/phone.log)" -gt "$n" ] && echo "通过  把手挪开后，原来的地方点得到手机" || echo "失败  把手挪开后，原来的地方点不到手机"
pull 754 784 150; expect "IsViewable 88x128" "从新位置拖去收起"; [ "$(place)" = 720 ] && echo "通过  收起后的标签在同一行" || echo "失败  标签在 $(place)"; pull 1876 784 -60; expect "IsViewable 1180x1040" "再打开"; at_edge "28x128+740+720" "把手还在挪过的地方"
slide 754 784 -300; at_edge "28x128+740+420" "挪回来"
n=$(grep -c '"type":"touch"' $OUT/phone.log); xdotool mousemove 1000 700 mousedown 1 mousemove 900 600 mousemove 754 484; sleep .1; xdotool mouseup 1; sleep .4; at_edge "28x128+740+420" "从手机画面滑到把手上，不会打开菜单"; grep '"type":"touch"' $OUT/phone.log | tail -1 | grep -qE '"(up|end|cancel)"' && echo "通过  手机收到完整的一次滑动" || echo "失败  $(grep '"type":"touch"' $OUT/phone.log | tail -1)"
gear(){ echo VAPI_shiftState=$1 >/tmp/car.new; [ -z "${2:-}" ] || echo $2=true >>/tmp/car.new; echo "GUI_blindSpotCamPositions=${3:-1,1,1,1}" >>/tmp/car.new; mv /tmp/car.new /tmp/car; }
echo "--- 挡位与摄像头"
gear P; expect "IsViewable 1180x1040" "P 挡保持所选的半屏"
gear R; expect IsUnMapped "挂 R 挡隐藏"; shot 6c-倒车
gear D; expect "IsViewable 1180x1040" "D 挡回到右侧半屏"; sleep 1; shot 6d-行驶; pull 754 484 -150; sleep .6; expect "IsViewable 1180x1040" "行驶中向左拖不会变全屏"; shot 6e-行驶中菜单
gear D GUI_blindspotCameraShowing; sleep 1; expect "IsViewable 1180x1040" "盲区画面在左侧时导航不消失"; shot 6f-盲区画面在左侧
gear D GUI_blindspotCameraShowing 1,2,1,1; expect IsUnMapped "盲区画面可能压到半屏时隐藏"
gear D; expect IsViewable "盲区画面结束后恢复"
gear P; sleep .5; pull 754 484 -150; expect "IsViewable 1920x1040" "停车后手动拖成全屏，立即生效"
gear R; expect IsUnMapped "再次倒车隐藏"; gear P; expect "IsViewable 1180x1040" "倒车结束先回到半屏"; sleep 3; expect "IsViewable 1920x1040" "停稳 5 秒后恢复全屏"
gear P GUI_gearStripShowingRequest; expect "IsViewable 1180x1040" "踩下刹车，马上让出左边的换挡条"; sleep .5; pull 754 484 -150; at_edge "630x*+740+*" "这时往左拖，菜单说明先松开刹车"; expect "IsViewable 1180x1040" "踩着刹车不会变全屏"; shot 6g-踩着刹车
gear P; sleep 2; expect "IsViewable 1180x1040" "刚松开时先不动"; sleep 1; expect "IsViewable 1920x1040" "松开 5 秒后恢复全屏"; at_edge "28x128+0+420" "菜单自己收起" 120
pull 14 484 150; expect "IsViewable 1180x1040" "拖回半屏"
gear P GUI_backupCameraShowing; expect IsUnMapped "手动打开倒车影像时隐藏"
gear SNA; expect IsUnMapped "挡位无效时隐藏"
gear P; expect IsViewable "P 挡恢复"
kill -STOP $DAE; expect IsUnMapped "守护进程卡死时隐藏"
kill -CONT $DAE; expect IsViewable "守护进程恢复后显示"
kill -STOP $CAR; expect IsUnMapped "车机不回应时隐藏"
kill -CONT $CAR; expect IsViewable "车机恢复回应后显示"
kill -9 $CAR; expect IsUnMapped "读值服务消失时隐藏"
/bench/fake_car /tmp/car & CAR=$!
expect IsViewable "读值服务回来后显示"
echo stop >&4; sleep 1.2; shot 7-手机停止画面
echo play >&4; sleep 1.2; shot 8-画面恢复
echo "--- 手机自己停止投屏"
paired(){ grep -c '"event":"paired"' $OUT/phone.log; }
before=$(paired); echo hot >&4; sleep 4; shot 8a-手机太热
[ "$(paired)" = "$before" ] && echo "通过  手机太热停止后不去重连" || echo "失败  手机太热停止后仍在重连"
tap 1218 695; expect "IsViewable [3-6]??x128" "收起时标签说明原因"; shot 8b-手机太热（收起状态）
echo cast >&4; for _ in $(seq 80); do [ "$(paired)" -gt "$before" ] && break; sleep .1; done
[ "$(paired)" -gt "$before" ] && echo "通过  手机重新开始后自动连上" || echo "失败  手机重新开始后没有连上"
expect "IsViewable 1180x1040" "画面回来时自动展开"; sleep 1; shot 8c-重新开始
kill -9 $PRES; sleep .5; $BIN/evui-tesla-presenter --ipc-socket /tmp/p.sock 2>>$OUT/presenter.log & PRES=$!; sleep 2; shot 9-上屏程序重启
kill -9 $DAE; expect IsUnMapped "守护进程被杀时隐藏"; shot 10-守护进程被杀
mkdir -p /tmp/state/files; ST=/tmp/status.json
$BIN/evui-tesla-daemon --ipc-socket /tmp/p.sock --data-dir /tmp/state --phone-ip $IP --status-file $ST --request-file /tmp/state/files/request.json >>$OUT/daemon.log 2>&1 & DAE=$!; sleep 6; shot 11-守护进程重启后
echo "--- EvuiOS 控制页"
ask(){ echo "$1" >/tmp/state/files/new; mv /tmp/state/files/new /tmp/state/files/request.json; }
page(){ for _ in $(seq 40); do grep -q "$1" $ST && { cp $ST "$OUT/page-$2.json"; echo "通过  控制页：$2"; return; }; sleep .1; done; echo "失败  控制页：$2：$(head -c 600 $ST)"; }
page '"label":"收起画面"' 投屏中
ask '{"do":"hide"}'; expect "IsViewable 88x128" "控制页收起画面"; page '"label":"显示画面"' 已收起
ask '{"do":"open"}'; expect "IsViewable 1180x1040" "控制页显示画面"
opened(){ echo "{\"open\":$1}" >/tmp/state/files/p; mv /tmp/state/files/p /tmp/state/files/page.json; sleep .5; }
opened true; ask '{"do":"hide"}'; expect "IsViewable 40x128" "控制页开着时，收起后直接是窄条"; shot 18-控制页开着时的标签; opened false; expect "IsViewable 88x128" "离开控制页后标签说明画面在哪"; ask '{"do":"open"}'; expect "IsViewable 1180x1040" "再显示画面"
ask '{"do":"hide"}'; expect "IsViewable 88x128" "再次收起"
ask '{"do":"disconnect"}'; page '"label":"连接"' 可以连接; sleep 6.5; expect IsUnMapped "断开后屏幕上什么都不留"
ask '{"do":"connect","phone":"fake-phone-1"}'; expect "IsViewable 1180x1040" "控制页连接手机，画面自动出现"; page '"label":"收起画面"' 重新连上
echo "--- 键盘"
field(){ local want="$1" what="$2"; for _ in $(seq 60); do grep '"event":"field"' $OUT/phone.log | tail -1 | grep -q "$want" && { echo "通过  $what"; return; }; sleep .05; done; echo "失败  $what：$(grep '"event":"field"' $OUT/phone.log | tail -1)"; }
keyboard(){ local want="$1" what="$2" n; for _ in $(seq 60); do n=$(xwininfo -name EVUIView -tree 2>/dev/null | grep ' 1180x476' | awk '{print $NF}'); [ -n "$n" ] && xwininfo -id $(xwininfo -name EVUIView -tree | awk '/ 1180x476/{print $1}') | grep -q "Map State: $want" && { echo "通过  $what（$n）"; return; }; sleep .05; done; echo "失败  $what：$n"; }
# 键盘在窗口右下角：x=740..1920，y=624..1100，全屏和半屏都一样。每个键宽约 116，三行字母的中心在 y=784、872、960。
KX=740
type_in(){ local s=$1 c i r p x y; for ((i=0;i<${#s};i++)); do c=${s:$i:1}; for r in "qwertyuiop 69 784" "asdfghjkl 127 872" "zxcvbnm 243 960"; do set -- $r; case $1 in *$c*) p=${1%%$c*}; tap $((KX+$2+${#p}*116)) $3;; esac; done; done; }
echo search >&4; keyboard IsViewable "点搜索框弹出键盘"; sleep .4; shot 13a-键盘刚打开
day(){ printf 'VAPI_shiftState=P\nGUI_blindSpotCamPositions=1,1,1,1\nGUI_dayMode=%s\n' $1 >/tmp/car.new; mv /tmp/car.new /tmp/car; }
tone(){ local v; for _ in $(seq 40); do v=$(corners 1180x476+740+624); awk -v v="$v" -v w="$1" 'BEGIN{exit !(w=="亮" ? v>0.7 : v<0.35)}' && { echo "通过  $2（亮度 $v）"; return; }; sleep .1; done; echo "失败  $2：亮度 $v"; }
day true; tone 亮 "车换成白天，键盘跟着变浅"; tap 754 484; sleep .6; shot 13a2-白天的键盘和菜单; tap 754 484; day false; tone 暗 "车换回夜间，键盘变回深色"
type_in shenzhen; sleep .3; shot 13b-打拼音; field "shen'zhen" "拼音显示在手机的输入框里"
tap 790 680; field '"text":"深圳"' "点候选词，字进手机"
type_in cdz; field "c'd'z" "首字母"; tap 1800 1056; field '"text":"深圳充电桩"' "搜索键把剩下的拼音一起转成字"; keyboard IsUnMapped "搜索后键盘收起"
echo search >&4; keyboard IsViewable "再点搜索框"; sleep .4; shot 13c-上次搜过的在最前
xdotool mousemove 1850 960 mousedown 1; sleep .15; shot 13d-按下退格; sleep .5; xdotool mouseup 1
echo chat >&4; sleep .5; shot 13e-聊天输入框; echo number >&4; sleep .5; shot 13f-电话号码
keys_at(){ xwininfo -id $(xwininfo -name EVUIView -tree | awk '/ 1180x476/{print $1}') | awk '/Absolute upper-left/{printf "%s ",$4}'; }; half_at=$(keys_at)
pull 754 484 -150; expect "IsViewable 1920x1040" "键盘开着时变全屏"; sleep .6; shot 13g-全屏键盘; keyboard IsViewable "全屏时键盘还在"
[ "$(keys_at)" = "$half_at" ] && [ "$half_at" = "740 624 " ] && echo "通过  全屏和半屏时键盘在同一个位置" || echo "失败  键盘在半屏时位于 $half_at，全屏时位于 $(keys_at)，都应为 740 624"
pull 14 484 150; expect "IsViewable 1180x1040" "拖回半屏"; sleep .6
tap 1864 680; keyboard IsUnMapped "点收起"; grep -q '"action":"dismiss"' $OUT/phone.log && echo "通过  收起时告诉手机" || echo "失败  收起时没有告诉手机"
echo leave >&4; sleep .5
slide 754 484 416; at_edge "28x128+740+836" "把手挪到键盘会占的地方"; echo search >&4; keyboard IsViewable "弹出键盘"; at_edge "28x128+740+488" "把手让到键盘上方"; shot 13h-把手让开键盘
slide 754 552 -80; at_edge "28x128+740+408" "键盘开着时也能接着挪"; echo leave >&4; keyboard IsUnMapped "键盘收起"; at_edge "28x128+740+408" "停在挪到的地方"; slide 754 472 60; sleep .3; slide 754 532 -48; at_edge "28x128+740+420" "挪回原处"
echo "--- 语音"
asked(){ local want="$1" n="$2" what="$3"; for _ in $(seq 60); do [ "$(grep -c "$want" $OUT/phone.log)" -ge "$n" ] && { echo "通过  $what"; return; }; sleep .05; done; echo "失败  $what"; }
speak(){ tap 1768 680; }
echo search >&4; keyboard IsViewable "点搜索框弹出键盘"; sleep .3; shot 14a-带话筒的键盘
speak; asked '"type":"voice-start"' 1 "点话筒，手机开始听"; sleep .2; shot 14b-打开麦克风; echo hear >&4; sleep .3; shot 14c-等说话
echo "hear 虹桥火车站" >&4; sleep .3; shot 14d-边说边出字; echo "heard 虹桥火车站" >&4; sleep .4; shot 14e-马上搜索
for _ in $(seq 60); do grep '"enter":true' $OUT/phone.log | tail -1 | grep -q '"text":"虹桥火车站"' && break; sleep .05; done
grep '"enter":true' $OUT/phone.log | tail -1 | grep -q '"text":"虹桥火车站"' && echo "通过  自动搜索，字只填了一遍" || echo "失败  $(grep '"enter":true' $OUT/phone.log | tail -1)"; keyboard IsUnMapped "搜索后键盘收起"
echo chat >&4; keyboard IsViewable "点聊天输入框"; sleep .3; n=$(grep -c '"enter":true' $OUT/phone.log); speak; sleep .3; echo hear >&4; echo "heard 我马上到" >&4; sleep 3
[ "$(grep -c '"enter":true' $OUT/phone.log)" = "$n" ] && echo "通过  聊天内容不会自动发出" || echo "失败  聊天内容自动发出了"; shot 14f-聊天说完
speak; sleep .3; echo "deaf 请先在手机 EVUI「设备与权限」中授予麦克风权限" >&4; sleep .3; shot 14g-没有麦克风权限
tap 1000 1036; sleep .3; speak; asked '"type":"voice-start"' 4 "再点话筒"; echo leave >&4; asked '"cancel":true' 1 "输入框没了就停止听"
echo "--- 声音从哪出"
sound(){ printf 'VAPI_shiftState=P\nGUI_blindSpotCamPositions=1,1,1,1\nBLUETOOTH_A2DPState=%s\nBLUETOOTH_A2DPSourceName=%s\nGUI_mediaNowPlayingSource=%s\nPARROT_playerState=%s\n%s\n' "$1" "${2:-}" "${3:-8}" "${4:-Stop}" "${5:-}" >/tmp/car.new; mv /tmp/car.new /tmp/car; }
hint(){ local want="$1" what="$2" n; for _ in $(seq "${3:-60}"); do n=$(pieces | grep -c '^780x'); [ "$n" = "$want" ] && { echo "通过  $what"; return; }; sleep .1; done; echo "失败  $what"; }
sound Connected 测试手机; page '声音走车机蓝牙，来自“测试手机”' 声音走车机蓝牙
sound Disconnected; page '声音还在手机上' 声音还在手机上; sleep 6; hint 0 "刚断开蓝牙时先不打扰" 1; hint 1 "10 秒后提示声音还在手机上"; shot 12-声音还在手机上
tap 1806 156; hint 0 "点知道了后提示消失"
tap 754 484; sleep .6; shot 12a-菜单里的声音说明; sleep 6.5
echo browser >&4; page '仅浏览器' 手机声音设成仅浏览器; hint 1 "手机设成仅浏览器时提示" 130; shot 12b-仅浏览器
echo phone >&4; hint 0 "手机改回来后提示消失"; sound Connected 测试手机
echo "--- 车机在放别的音源"
sound Connected 测试手机 1 Stop; sleep 4.5; hint 0 "手机没在播放时不打扰" 1
sound Connected 测试手机 1 Play; sleep .8; hint 0 "刚开始播放时先等一下" 1; hint 1 "3 秒后提示车机没在放手机的声音"; shot 15a-车机在放别的
page '切到手机声音' 控制页有切换按钮; tap 1806 156; sleep .4; shot 15b-正在切; sleep 1.2; grep -q GUI_mediaNowPlayingSource=8 /tmp/car && echo "通过  车机收到切换请求" || echo "失败  车机没有收到切换请求"; shot 15c-已切换; page '声音走车机蓝牙，来自' 切换后控制页恢复正常; hint 0 "切好后提示消失"
sound Connected 测试手机 13 Play stubborn=1; page '车机没在放手机的声音' 又换成别的音源; tap 754 484; sleep .6; shot 15d-菜单里能切; tap 1069 546; sleep 6; page '在音源里选蓝牙' 车机没切时说明手动怎么切; shot 15e-没有切过去; sound Connected 测试手机; sleep 4
echo "--- 画面比例"
# 白色方块在画面正中，200×200。量它在屏幕上的宽和高（避开左边缘的把手）：一样长就没有变形。
box(){ import -window root /tmp/b.png; convert /tmp/b.png -crop "${1:-1100x860+800+200}" +repage -threshold 90% -format '%@' info: ; }
square(){ local want="$1" what="$2" b w h t0=$(date +%s%N) t=0; while [ $t -lt "${4:-5000}" ]; do b=$(box ${3:-}); t=$(( ($(date +%s%N)-t0)/1000000 )); w=${b%%x*}; h=${b#*x}; h=${h%%+*}; [ "$w" -ge $((want-4)) ] && [ "$w" -le $((want+4)) ] && [ $((w>h?w-h:h-w)) -le 4 ] && { echo "通过  $what（方块 ${w}×$h，$t 毫秒）"; return; }; sleep .1; done; echo "失败  $what：方块 $b，应为 $want"; }
place_of(){ grep '"type":"touch"' $OUT/phone.log | tail -1 | grep -oE '"normalized[XY]":[0-9.]+' | cut -d: -f2 | cut -c1-5 | tr '\n' ' '; }
at(){ place_of | awk -v x=$1 -v y=$2 '{exit !(($1-x)^2<9e-6 && ($2-y)^2<9e-6)}' && echo "通过  $3" || echo "失败  $3：点到了 $(place_of)，应为 $1 $2"; }
touches(){ grep -c '"type":"touch"' $OUT/phone.log; }
display -window root -size 1920x1200 xc:'#2f5d46' # 露出来的车机页面
# 窗口露在外面的部分。竖着的手机只占右边一条，其余位置看得见、也点得到车机。
extents(){ xwininfo -shape -name EVUIView 2>/dev/null | awk '/No window shape/{print "整个窗口"} /Window shape extents/{print $4}'; }
shape(){ local want="$1" what="$2" e; for _ in $(seq 40); do e=$(extents); case "$e" in $want) echo "通过  $what（$e）"; return;; esac; sleep .1; done; echo "失败  $what：$e，应为 $want"; }
# 车机页面用 xev 代替，压在投屏窗口下面，记下它收到的点按。
car_page(){ xev -name CAR -geometry 1100x900+760+100 -event button >/tmp/xev.log 2>&1 & XEV=$!; sleep 1.6; }
gets(){ local a=$(grep -c ButtonPress /tmp/xev.log) p=$(touches); tap $1 $2; sleep .4; local who=没有人; [ "$(grep -c ButtonPress /tmp/xev.log)" -gt "$a" ] && who=车机; [ "$(touches)" -gt "$p" ] && who=手机; [ "$who" = "$3" ] && echo "通过  $4" || echo "失败  $4：点到了$who"; }
SLIM=400x860+1510+200 # 竖着的画面从 x=1452 开始，把手也在那里。
echo "show 2" >&4; square 193 "手机竖着镜像，不变形，撑满高度" $SLIM; shape "46?x1040+71?+0" "窗口只占右边一条"; at_edge "28x128+145?+420" "把手跟到画面的左边"; shot 17a-竖着镜像
car_page; gets 1000 500 车机 "左边点得到车机"; gets 1700 500 手机 "右边点的是手机"; shot 17j-下面是车机页面; kill $XEV; sleep .5
tap 1789 320; sleep .3; at .555 .25 "点哪里就是哪里"
tap 1466 484; sleep .6; at_edge "630x*+1290+*" "菜单比画面宽时靠右摆，露全"; shape "630x1040+550+0" "窗口跟着让出菜单的位置"; shot 17b-竖着时的菜单; sleep 6.5; shape "46?x1040+71?+0" "菜单收起后又只占一条"
echo "turn 3" >&4; square 123 "手机横过来，分屏里完整显示"; shape 整个窗口 "用回整个分屏"; shot 17c-横着镜像
n=$(touches); tap 1000 1000; sleep .3; [ "$(touches)" = "$n" ] && echo "通过  点黑边不会误触手机" || echo "失败  点黑边传到了手机：$(place_of)"
tap 1000 580; sleep .3; at .220 .5 "横着时点的位置也对"
echo "turn 4" >&4; sleep 1.5; square 123 "左边是黑的、右边有内容时不会当成竖着"
echo "show 1" >&4; sleep 1; before; pull 754 484 -150; expect "IsViewable 1920x1040" "车机桌面变全屏"; stays "手机排好版之前，画面停在右边"; shot 17d-手机还没排好版; sleep 2; moved "排好版后占满全屏"; shot 17e-手机排好版
echo "show 2" >&4; expect "IsViewable 1180x1040" "全屏时改成竖着镜像，自动让出左边"; square 193 "画面不变形" $SLIM; pull 1466 484 -150; sleep .6; expect "IsViewable 1180x1040" "竖着时往左拖不会变全屏"; shot 17f-竖着时想变全屏; sleep 6.5
echo "turn 3" >&4; expect "IsViewable 1920x1040" "手机横过来，马上变回全屏"; square 193 "全屏里马上摆好，不变形" 1860x860+60+200 1500; shot 17g-横着全屏
pull 14 484 150; expect "IsViewable 1180x1040" "横着镜像时拖成半屏"; square 123 "手机不会重新排版，马上按比例缩好" "" 1500; pull 754 484 -150; expect "IsViewable 1920x1040" "拖回全屏"
echo "turn 2" >&4; expect "IsViewable 1180x1040" "竖回来又让出左边"; shape "46?x1040+71?+0" "又只占一条"
echo stop >&4; expect "IsViewable 1920x1040" "手机停止画面时，说明页用整个窗口"; shape 整个窗口 "说明页没有被裁"; shot 17h-竖着时停止画面; echo play >&4; shape "46?x1040+71?+0" "画面回来又只占一条"
echo "show 1" >&4; expect "IsViewable 1920x1040" "换回车机桌面"; sleep 1.5; pull 14 484 150; expect "IsViewable 1180x1040" "拖回半屏"; sleep 2.5; shape 整个窗口 "分屏是完整的"; shot 17i-分屏排好版
echo fixed >&4; before; pull 754 484 -150; expect "IsViewable 1920x1040" "手机里固定了分辨率，照样能变全屏"; stays "先等手机排版"; sleep 2; moved "手机没有重新排版，就按比例摆在中间"; shot 17k-手机固定了分辨率
pull 14 484 150; expect "IsViewable 1180x1040" "拖回半屏"; sleep .5; before; pull 754 484 -150; expect "IsViewable 1920x1040" "再变全屏"; moved "知道它不会重新排版，这次不再等"; echo follow >&4; pull 14 484 150; expect "IsViewable 1180x1040" "又拖回半屏"; sleep 1.5
echo "--- 画面跟手，卡了有交代"
stats(){ echo stats >&4; sleep .3; grep '"event":"stats"' $OUT/phone.log | tail -1; }
number(){ stats | grep -o "\"$1\":[0-9.]*" | head -1 | cut -d: -f2; }
page '"label":"收起画面"' 开始前在投屏; s=$(stats); echo "$s" | grep -q '"fpsSource":"presented"' && echo "$s" | grep -q roundTripTimeMs && echo "通过  手机每秒收到画面和信号情况：$(number decodedFps) 帧，车内延迟 $(number decodeTimeMs) 毫秒" || echo "失败  手机没收到上报：$s"
r0=$(number recoveryCount); kill -STOP $PRES; sleep 1.5; kill -CONT $PRES; sleep 2.6; r1=$(number recoveryCount); q=$(number decodeQueueSize); l=$(number decodeTimeMs)
[ "${r1%.*}" -gt "${r0%.*}" ] && [ "${q%.*}" -le 3 ] && [ "${l%.*}" -lt 150 ] && echo "通过  上屏程序卡 1.5 秒后不补旧画面（跳过 $((r1-r0)) 次，排队 $q 帧，车内延迟 $l 毫秒）" || echo "失败  卡顿后没跟上：跳过 $r0→$r1，排队 $q，延迟 $l"
OLD=1000x300+800+780; a=$(corners $OLD) # 提示下面的一大块画面
dimmed(){ local b=$(corners $OLD); awk -v a=$a -v b=$b -v lo=$1 -v hi=$2 'BEGIN{exit !(b/a>lo && b/a<hi)}' && echo "通过  $3（亮度 $a → $b）" || echo "失败  $3：亮度 $a → $b"; }
middle(){ pieces | awk -F'[x+]' -v x=$1 -v y=$2 '$1==780 && ($3+$1/2-x)^2<=4 && ($4+$2/2-y)^2<=4 {f=1} END{exit !f}' && echo "通过  $3" || echo "失败  $3：$(pieces | tr '\n' ' ')"; }
n=$(grep -c '"type":"touch"' $OUT/phone.log); echo freeze >&4; sleep .5; hint 1 "手机没有回应时说明" 40; dimmed .35 .55 "停住的旧画面压暗"; middle 1330 580 "说明放在画面中间"; shot 16a-手机没有回应; tap 1200 700; page '手机没有回应' 控制页同样说明
tap 754 484; hint 0 "打开菜单时，说明写在菜单里"; sleep .3; shot 16c-没有回应时的菜单; tap 754 484; hint 1 "收起菜单后，说明回到中间"
echo thaw >&4; hint 0 "手机恢复后提示消失" 20; sleep .5; dimmed .8 1.25 "画面恢复原来的亮度"; [ "$(grep -c '"type":"touch"' $OUT/phone.log)" = "$n" ] && echo "通过  没回应时按的不会在恢复后生效" || echo "失败  没回应时按的又生效了"
tap 1200 700; sleep .4; [ "$(grep -c '"type":"touch"' $OUT/phone.log)" -gt "$n" ] && echo "通过  恢复后马上能点" || echo "失败  恢复后点不动"; shot 16b-恢复
echo hot >&4; page '手机太热' 手机太热; page '"label":"知道了"' 手机太热
ask '{"do":"dismiss"}'; page '在手机的 EVUI 里点' 等手机开始投屏
top -b -n1 | grep -E "evui|fake" ; kill -TERM $DAE $PRES; sleep 1; ps aux | grep -E "evui-tesla" | grep -v grep | wc -l
ls -la /tmp/p.sock 2>&1 | tail -1
