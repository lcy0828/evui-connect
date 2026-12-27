#!/usr/bin/env python3
"""把投屏界面做成一个网页，不上车也能看、能点。

用法：python3 preview/build.py，得到 build/ui-preview/EVUI界面.html，双击打开。

窗口、菜单、标签和键盘由车机程序自己的界面代码画（编译成 wasm，见 evui-core/crates/evui-ui-preview），
EvuiOS 里的那一页是 evpkg/http/index.html 本身。手机画面在 pictures/ 里：real 开头的来自真手机的投屏录像（film.sh），
其余是模拟手机里真实 EVUI 应用的截图；同名的 json 记着手机上的时间和每个按钮的名字、位置。
特斯拉自己的界面是画的示意图（tesla.js）。改了界面代码，重新运行一次即可。"""
import base64
import gzip
import json
import pathlib
import subprocess

HERE = pathlib.Path(__file__).resolve().parent
NATIVE = HERE.parent
CORE = NATIVE.parent / 'evui-core'
OUT = NATIVE / 'build/ui-preview/EVUI界面.html'
STYLE = '<link rel="stylesheet" href="/sdk/v1/evuios.css">'
# EvuiOS 给应用的接口，在这里由外层网页回答。
EVUIOS = '''<script>
let asked = 0;
const evuios = { call: (method, params) => new Promise((done) => {
  const evui = ++asked;
  addEventListener('message', function heard({ data }) { if (data?.evui === evui) { removeEventListener('message', heard); done(data.out); } });
  parent.postMessage({ evui, method, params }, '*');
}) };
</script>'''


def base64_of(data):
    return base64.b64encode(data).decode()


def in_script(value):
    return json.dumps(value, ensure_ascii=False).replace('</', '<\\/')


def picture(p):
    about = json.loads(p.with_suffix('.json').read_text()) if p.with_suffix('.json').exists() else {}
    if isinstance(about, list):
        about = {'spots': about}
    film = p.with_suffix('.mp4')
    return {
        'src': 'data:image/webp;base64,' + base64_of(p.read_bytes()),
        **({'film': 'data:video/mp4;base64,' + base64_of(film.read_bytes())} if film.exists() else {}),
        'time': about.get('time', ''),
        'spots': about.get('spots', []),
    }


def main():
    subprocess.run(['cargo', 'build', '--release', '--quiet', '--target', 'wasm32-unknown-unknown', '-p', 'evui-ui-preview'], cwd=CORE, check=True)
    wasm = (CORE / 'target/wasm32-unknown-unknown/release/evui_ui_preview.wasm').read_bytes()
    pictures = {p.stem: picture(p) for p in sorted((HERE / 'pictures').glob('*.webp'))}
    css = {name: (HERE / 'evuios' / f'{name}.css').read_text() for name in ('evuios', 'dark', 'light')}
    page = (NATIVE / 'evpkg/http/index.html').read_text()
    assert STYLE in page, 'EvuiOS 里的页面换了引用样式的写法'
    html = (HERE / 'index.html').read_text()
    for mark, value in {
        '__TESLA__': (HERE / 'tesla.js').read_text(),
        '__WASM__': base64_of(gzip.compress(wasm, 9)),
        '__PICS__': in_script(pictures),
        '__THEMES__': in_script({'dark': css['dark'], 'light': css['light']}),
        '__CONTROL__': in_script(page.replace(STYLE, f'<style>{css["evuios"]}/*THEME*/</style>{EVUIOS}')),
        '__ICON__': 'data:image/svg+xml;base64,' + base64_of((NATIVE / 'evpkg/icon.svg').read_bytes()),
    }.items():
        assert html.count(mark) == 1, f'{mark} 应该正好出现一次'
        html = html.replace(mark, value)
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(html)
    print(f'{OUT}，{OUT.stat().st_size / 1e6:.1f} MB')


if __name__ == '__main__':
    main()
