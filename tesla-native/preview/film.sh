#!/bin/bash
# 从真手机的投屏录像里取三张画面，给网页预览用：桌面、地图和音乐并排、全屏地图（几秒会动的）。
# 用法：preview/film.sh，素材是 release/promo/evui-demo.mp4，结果在 preview/pictures/real-full-*。
# 录像是用浏览器投屏录的，左上角有一条只有浏览器版才有的状态条，拿同一版面里没有它的一帧盖掉；左右各裁 9 个像素，凑成窗口的比例。
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"; IN="$HERE/../../release/promo/evui-demo.mp4"; OUT="$HERE/pictures"; T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
FIT="crop=1950:1056:9:0,scale=1920:1040:flags=lanczos"
still(){ ffmpeg -v error -y -ss "$1" -i "$IN" -frames:v 1 "$T/$2.png"; }
patch="[1]crop=366:76:470:40[p];[0][p]overlay=470:40,$FIT"
still 23.5 a; ffmpeg -v error -y -i "$T/a.png" -vf "delogo=x=470:y=140:w=366:h=84,$FIT" "$T/home.png"
still 42.05 b; still 69.4 c; ffmpeg -v error -y -i "$T/b.png" -i "$T/c.png" -filter_complex "$patch" "$T/pair.png"
still 84.3 d; ffmpeg -v error -y -ss 79.3 -t 3.2 -i "$IN" -i "$T/d.png" -filter_complex "$patch,fps=30,format=yuv420p" -an -c:v libx264 -preset slow -crf 25 -g 96 -movflags +faststart "$OUT/real-full-nav.mp4"
ffmpeg -v error -y -ss 0.2 -i "$OUT/real-full-nav.mp4" -frames:v 1 "$T/nav.png" # 第一帧的钟还差一分钟
for n in home pair nav; do cwebp -quiet -q 82 "$T/$n.png" -o "$OUT/real-full-$n.webp"; done
ls -la "$OUT"/real-full-*
