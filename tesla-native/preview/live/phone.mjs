// 在局域网里找开着的 EVUI。手机应用会在 Wi-Fi 里公布自己，用系统的 dns-sd 去听。
import {spawn} from 'node:child_process';
import net from 'node:net';

/** 听几秒 dns-sd 的输出，每一行交给 `line`；`line` 返回 true 就提前结束。 */
const listen = (args, ms, line) => new Promise((done) => {
  const p = spawn('dns-sd', args, {stdio: ['ignore', 'pipe', 'ignore']}); let left = '';
  const end = () => {clearTimeout(timer); p.kill(); done()}, timer = setTimeout(end, ms);
  p.on('error', end); p.on('exit', end);
  p.stdout.on('data', (d) => {const lines = (left + d).split('\n'); left = lines.pop(); if (lines.some(line)) end()});
});
/** 正在公布自己的手机地址。只听，不连接手机。 */
export async function announced() {
  const names = new Set(), hosts = new Set(), ips = new Set();
  await listen(['-B', '_evui._tcp', 'local.'], 2500, (l) => {const m = / Add .*_evui\._tcp\.\s+(.+)$/.exec(l); if (m) names.add(m[1].trim())});
  await Promise.all([...names].map((n) => listen(['-L', n, '_evui._tcp', 'local.'], 2500, (l) => {const m = /can be reached at (\S+?)\.?:\d+/.exec(l); if (m) hosts.add(m[1]); return !!m})));
  await Promise.all([...hosts].map((h) => listen(['-G', 'v4', h], 2500, (l) => {const m = / Add .*?\s(\d+\.\d+\.\d+\.\d+)\s/.exec(l); if (m) ips.add(m[1]); return !!m})));
  return [...ips];
}
/** 问一下这个地址是不是 EVUI 手机。只认局域网里的地址。 */
export async function greet(ip) {
  if (!net.isIPv4(ip) || !/^(10\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.|169\.254\.|127\.0\.0\.1$)/.test(ip)) return null;
  try {
    const about = await (await fetch(`http://${ip}:8786/api/discovery`, {signal: AbortSignal.timeout(2500), redirect: 'error'})).json();
    return about.product === 'EVUI' ? {ip, name: String(about.deviceName || '').slice(0, 40) || 'Android 手机', casting: about.castingEnabled !== false} : null;
  } catch {return null}
}
export const nearby = async () => (await Promise.all((await announced()).map(greet))).filter(Boolean);
