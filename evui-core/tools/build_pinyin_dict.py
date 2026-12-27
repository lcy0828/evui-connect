#!/usr/bin/env python3
"""生成车机键盘的拼音词库 crates/evui-tesla-daemon/assets/pinyin.txt。

用法：python3 -I build_pinyin_dict.py <数据目录> <pinyinEngine.ts> <输出文件>
数据目录里需要：
  jieba.txt   https://github.com/fxsjy/jieba            jieba/dict.txt        （MIT，词与词频）
  pinyin.txt  https://github.com/mozillazg/pinyin-data  kMandarin_8105.txt    （MIT，单字常用读音）
  pinyin-all.txt  同上                                  pinyin.txt            （MIT，单字全部读音）
  phrase.txt  https://github.com/mozillazg/phrase-pinyin-data  large_pinyin.txt（MIT，词的读音）
pinyinEngine.ts 是本仓库网页端的车载短语。

输出每行：chong'dian'zhuang<TAB>充电桩m…，每个词后跟一个字母表示词频（a 最低，每级约 2 倍）。
"""
import math, re, sys, unicodedata
from pathlib import Path

data, engine, out = Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3])
# jieba 的词频较旧，这些车上常搜的词要补上。
EXTRA = """充电桩 超充站 超级充电站 换电站 快充站 服务区 停车场 地下停车场 地库 洗车 加油站 收费站 高铁站 火车站 地铁站 航站楼
出发层 到达层 万达广场 万象城 万象汇 大悦城 来福士 印象城 吾悦广场 奥特莱斯 山姆 山姆会员店 盒马 盒马鲜生 开市客 宜家 沃尔玛
星巴克 瑞幸 瑞幸咖啡 肯德基 麦当劳 海底捞 喜茶 奈雪 蜜雪冰城 库迪 特斯拉 特斯拉中心 特斯拉超充 蔚来 小鹏 理想 小米 比亚迪
卫生间 便利店 电影院 体育馆 图书馆 医院 人民医院 中医院 妇幼保健院 急诊 小学 中学 大学 幼儿园 派出所 营业厅 酒店 民宿 公寓
产业园 科技园 软件园 写字楼 创意园 工业园 小区 花园 广场 大厦 中心 公园 步行街 古镇 景区 游客中心 南门 北门 东门 西门 北站 南站 东站 西站 机场 高铁 地铁
高架 环路 国道 省道 高速 高速路口 立交桥 隧道 导航 回家 公司 附近 路况 避开拥堵 哔哩哔哩 抖音 微信 网易云音乐 播客""".split()

# 路上回消息常用、旧语料里却少见的话。
SPOKEN = """你好 您好 谢谢 好的 收到 可以 没事 不用 稍等 到了 到家 马上 出发 路上 堵车 开车 等我 等等 在哪 在哪里 几点 多久 晚点
回家 吃饭 下班 上班 接你 接我 电话 微信 一会儿 差不多 没问题 不好意思 晚安 早上好 导航 歌曲 音乐""".split()

def plain(s):
    s = s.replace("ü", "v").replace("ǖ", "v").replace("ǘ", "v").replace("ǚ", "v").replace("ǜ", "v")
    s = "".join(c for c in unicodedata.normalize("NFD", s) if not unicodedata.combining(c))
    return s.lower()

def drawable(word):
    try:
        return all(len(c.encode("gb2312")) == 2 and "\u4e00" <= c <= "\u9fff" for c in word)
    except UnicodeEncodeError:
        return False

common, every = {}, {}
for name, table in (("pinyin.txt", common), ("pinyin-all.txt", every)):
    for m in re.finditer(r"^U\+([0-9A-F]+): (\S+)", (data / name).read_text("utf-8"), re.M):
        table[chr(int(m[1], 16))] = [plain(p) for p in m[2].split(",")]
# 没有元音的读音（嗯 n、哼 hng）只会让切分出错：打 n 的人想要的是“你”。
SYLLABLE = re.compile(r"^(?=.*[aeiouv])[a-z]{1,6}$")
common["嗯"] = ["en"]
phrases = {}
for line in (data / "phrase.txt").read_text("utf-8").splitlines():
    if ": " in line and line[0] != "#":
        w, p = line.split(": ", 1)
        phrases.setdefault(w, [plain(x) for x in p.split()])

entries, single = {}, {}
def add(word, reading, freq):
    if len(word) == len(reading) and all(SYLLABLE.match(r) for r in reading):
        slot = entries.setdefault("'".join(reading), {})
        slot[word] = max(slot.get(word, 0), freq)

def reading(word):
    known = phrases.get(word)
    if known:
        return known
    # 没有现成读音时，用其中最长的已知词拼起来，再退回单字常用读音。
    out, i = [], 0
    while i < len(word):
        for n in range(min(4, len(word) - i), 1, -1):
            if word[i:i + n] in phrases:
                out += phrases[word[i:i + n]]
                i += n
                break
        else:
            if word[i] not in common:
                return []
            out.append(common[word[i]][0])
            i += 1
    return out

for line in (data / "jieba.txt").read_text("utf-8").splitlines():
    word, freq, tag = line.split(" ")
    freq = int(freq)
    if not drawable(word):
        continue
    if len(word) == 1:
        single[word] = freq
    elif len(word) <= 6 and (freq >= 12 or (freq >= 3 and tag in ("ns", "nt", "nz"))):
        # 车上搜的多半是地方。
        add(word, reading(word), freq * 8 if tag == "ns" else freq)
for word in EXTRA:
    add(word, reading(word), 12000)
for word in SPOKEN:
    add(word, reading(word), 60000)
for spaced, words in re.findall(r'\["([a-z ]+)", \[([^\]]+)\]\]', engine.read_text("utf-8")):
    for rank, word in enumerate(re.findall(r'"([^"]+)"', words)):
        if drawable(word):
            add(word, spaced.split(" "), 2500 >> rank)
# 每个能显示的字都要打得出来；不常用的读音排在后面。
for code in range(0xB0A1, 0xF7FF):
    try:
        c = code.to_bytes(2, "big").decode("gb2312")
    except UnicodeDecodeError:
        continue
    usual = common.get(c, every.get(c, []))[:1]
    for r in dict.fromkeys(usual + every.get(c, [])):
        f = single.get(c, 1)
        add(c, [r], f if r in usual else max(1, f // 200))

lines = []
for key in sorted(entries):
    words = sorted(entries[key].items(), key=lambda x: -x[1])
    lines.append(key + "\t" + "".join(w + chr(97 + min(25, int(math.log2(f + 1)))) for w, f in words))
out.write_text("\n".join(lines) + "\n", "utf-8")
print(len(lines), "个读音,", sum(map(len, entries.values())), "个词,", out.stat().st_size // 1024, "KB")
