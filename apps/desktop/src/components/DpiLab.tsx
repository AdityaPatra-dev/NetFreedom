import React, { useState } from 'react';
import { Sliders, Terminal, RotateCcw, Activity, CheckCircle2, XCircle } from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import { DpiSettings, SiteTestResult } from '../types';

const DPI_MODES = [
  { id: 'auto', label: 'Auto (Recommended)', desc: 'Probes and selects the best working strategy' },
  { id: 'mode1', label: 'Mode 1 — Fragment + Reverse', desc: '-5 -e1 --native-frag --reverse-frag --port 5223' },
  { id: 'mode2', label: 'Mode 2 — Fragment by SNI', desc: '-9 --frag-by-sni --port 5223' },
  { id: 'mode3', label: 'Mode 3 — Fake Packets', desc: '-9 --fake-gen=5 --fake-from-hex=160301 --port 5223' },
  { id: 'mode4', label: 'Mode 4 — Basic', desc: '-9 --port 5223' },
  { id: 'mode5', label: 'Mode 5 — Fixed TTL (VAN 68)', desc: '-5 --set-ttl 4 -e1 --native-frag --reverse-frag --port 5223' },
];

interface DpiLabProps {
  dpiSettings: DpiSettings;
  setDpiSettings: React.Dispatch<React.SetStateAction<DpiSettings>>;
}

export const DpiLab: React.FC<DpiLabProps> = ({ dpiSettings, setDpiSettings }) => {
  const [testingSites, setTestingSites] = useState(false);
  const [siteResults, setSiteResults] = useState<SiteTestResult[] | null>(null);

  const generatedCommand = `ciadpi -i 127.0.0.1 -p ${dpiSettings.local_port} -s ${
    dpiSettings.split_pos
  } -f -1 -t ${dpiSettings.fake_ttl} ${dpiSettings.disorder ? '-d 1+s ' : ''}${
    dpiSettings.fake_rst ? '-r 1+s ' : ''
  }-A torst,redirect,ssl_err -s 1+s -d 2+s -A torst,redirect,ssl_err -f -1 -t 4 -r 1+s -A torst,redirect,ssl_err -o 1 -F`;

  const resetToCampusPreset = () => {
    setDpiSettings({
      split_pos: '1',
      fake_ttl: 3,
      disorder: false,
      fake_rst: false,
      local_port: 1080,
      dpi_mode: 'auto',
      discord_fix: true,
      riot_fix: true,
    });
  };

  const handleTestSites = async () => {
    setTestingSites(true);
    try {
      const isTauri = typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
      if (isTauri) {
        const res = await invoke<SiteTestResult[]>('test_blocked_sites');
        setSiteResults(res);
      } else {
        const res = await fetch('/api/test-sites');
        const data = await res.json();
        setSiteResults(data.results || []);
      }
    } catch {
      setSiteResults([
        { host: 'test', ok: false, status: 'Error running probe', latency_ms: 0 },
      ]);
    } finally {
      setTestingSites(false);
    }
  };

  return (
    <div className="flex-1 p-6 overflow-y-auto max-w-4xl mx-auto w-full">
      <div className="flex items-center justify-between mb-6">
        <div>
          <h2 className="text-lg font-bold text-white flex items-center space-x-2">
            <Sliders className="w-5 h-5 text-emerald-400" />
            <span>ByeDPI Desynchronization Lab</span>
          </h2>
          <p className="text-xs text-gray-400 mt-1">
            Fine-tune TCP and TLS packet fragmentation parameters to defeat campus and ISP DPI middleboxes.
          </p>
        </div>

        <button
          onClick={resetToCampusPreset}
          className="flex items-center space-x-1.5 px-3 py-1.5 rounded-lg bg-surface border border-gray-700 text-xs text-gray-300 hover:text-white hover:bg-surface-hover transition"
        >
          <RotateCcw className="w-3.5 h-3.5" />
          <span>Campus Preset</span>
        </button>
      </div>

      <div className="space-y-6">
        {/* Controls Card */}
        <div className="bg-surface/60 border border-gray-800 rounded-xl p-5 space-y-5">
          {/* DPI Strategy Mode (Windows GoodbyeDPI / Auto) */}
          <div>
            <div className="flex justify-between items-center mb-1.5">
              <label className="text-xs font-semibold text-gray-300">
                DPI Bypass Mode (NetUnblock Presets)
              </label>
              <span className="text-xs font-mono text-emerald-400">
                {dpiSettings.dpi_mode || 'auto'}
              </span>
            </div>
            <div className="grid grid-cols-2 sm:grid-cols-3 gap-2">
              {DPI_MODES.map((m) => (
                <button
                  key={m.id}
                  onClick={() => setDpiSettings((prev) => ({ ...prev, dpi_mode: m.id }))}
                  className={`p-2.5 rounded-lg border text-left transition ${
                    (dpiSettings.dpi_mode || 'auto') === m.id
                      ? 'bg-emerald-500/10 border-emerald-500 text-emerald-300'
                      : 'bg-surface border-gray-800 text-gray-400 hover:bg-surface-hover hover:text-gray-200'
                  }`}
                >
                  <div className="text-xs font-semibold">{m.label}</div>
                  <div className="text-[10px] text-gray-500 truncate mt-0.5">{m.desc}</div>
                </button>
              ))}
            </div>
          </div>

          {/* Discord & Riot Local Redirect DNS Fixes */}
          <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
            <label className="flex items-center space-x-3 p-3 rounded-lg border border-gray-800 bg-surface/40 cursor-pointer hover:bg-surface/80 transition">
              <input
                type="checkbox"
                checked={dpiSettings.discord_fix ?? true}
                onChange={(e) =>
                  setDpiSettings((prev) => ({ ...prev, discord_fix: e.target.checked }))
                }
                className="w-4 h-4 rounded text-emerald-500 focus:ring-0 bg-gray-800 border-gray-700 accent-emerald-500"
              />
              <div>
                <span className="text-xs font-semibold text-gray-200 block">
                  Discord Fix (Local Redirect DNS)
                </span>
                <span className="text-[10px] text-gray-500 block">
                  Redirects Discord & voice subdomains to unblocked Cloudflare IPv4.
                </span>
              </div>
            </label>

            <label className="flex items-center space-x-3 p-3 rounded-lg border border-gray-800 bg-surface/40 cursor-pointer hover:bg-surface/80 transition">
              <input
                type="checkbox"
                checked={dpiSettings.riot_fix ?? true}
                onChange={(e) =>
                  setDpiSettings((prev) => ({ ...prev, riot_fix: e.target.checked }))
                }
                className="w-4 h-4 rounded text-emerald-500 focus:ring-0 bg-gray-800 border-gray-700 accent-emerald-500"
              />
              <div>
                <span className="text-xs font-semibold text-gray-200 block">
                  Valorant / Riot CDN Fix
                </span>
                <span className="text-[10px] text-gray-500 block">
                  Redirects riotcdn.net away from blocked CloudFront routes (pairs with Mode 5).
                </span>
              </div>
            </label>
          </div>

          {/* Split Position */}
          <div>
            <div className="flex justify-between items-center mb-1.5">
              <label className="text-xs font-semibold text-gray-300">
                TLS SNI Split Position (`-s`)
              </label>
              <span className="text-xs font-mono text-emerald-400">{dpiSettings.split_pos}</span>
            </div>
            <div className="grid grid-cols-4 gap-2">
              {['1', '1+s', '2+s', '1+h'].map((pos) => (
                <button
                  key={pos}
                  onClick={() => setDpiSettings((prev) => ({ ...prev, split_pos: pos }))}
                  className={`py-2 rounded-lg border text-xs font-mono transition ${
                    dpiSettings.split_pos === pos
                      ? 'bg-emerald-500/10 border-emerald-500 text-emerald-400 font-bold'
                      : 'bg-surface border-gray-800 text-gray-400 hover:bg-surface-hover hover:text-gray-200'
                  }`}
                >
                  {pos}
                </button>
              ))}
            </div>
            <p className="text-[11px] text-gray-500 mt-1">
              `1` splits at byte 1 of the TLS record, defeating strict DPI appliances; `2+s` slices at byte 2 of the SNI.
            </p>
          </div>

          {/* Fake Packet TTL */}
          <div>
            <div className="flex justify-between items-center mb-1.5">
              <label className="text-xs font-semibold text-gray-300">
                Fake Packet Time-To-Live (`-t`)
              </label>
              <span className="text-xs font-mono text-emerald-400">TTL = {dpiSettings.fake_ttl}</span>
            </div>
            <input
              type="range"
              min="1"
              max="12"
              value={dpiSettings.fake_ttl}
              onChange={(e) =>
                setDpiSettings((prev) => ({ ...prev, fake_ttl: parseInt(e.target.value) }))
              }
              className="w-full accent-emerald-500 h-1.5 bg-gray-700 rounded-lg cursor-pointer"
            />
            <div className="flex justify-between text-[10px] text-gray-500 mt-1">
              <span>TTL 1 (Very Close)</span>
              <span>TTL 3 (Campus Gateway - Verified)</span>
              <span>TTL 12 (Deep ISP)</span>
            </div>
          </div>

          {/* Toggles */}
          <div className="grid grid-cols-2 gap-4 pt-2">
            <label className="flex items-center space-x-3 p-3 rounded-lg border border-gray-800 bg-surface/40 cursor-pointer hover:bg-surface/80 transition">
              <input
                type="checkbox"
                checked={dpiSettings.disorder}
                onChange={(e) =>
                  setDpiSettings((prev) => ({ ...prev, disorder: e.target.checked }))
                }
                className="w-4 h-4 rounded text-emerald-500 focus:ring-0 bg-gray-800 border-gray-700 accent-emerald-500"
              />
              <div>
                <span className="text-xs font-semibold text-gray-200 block">
                  TCP Segment Disordering (`-d 1+s`)
                </span>
                <span className="text-[10px] text-gray-500 block">
                  Delivers chunk 2 before chunk 1 to defeat in-line reassembly.
                </span>
              </div>
            </label>

            <label className="flex items-center space-x-3 p-3 rounded-lg border border-gray-800 bg-surface/40 cursor-pointer hover:bg-surface/80 transition">
              <input
                type="checkbox"
                checked={dpiSettings.fake_rst}
                onChange={(e) =>
                  setDpiSettings((prev) => ({ ...prev, fake_rst: e.target.checked }))
                }
                className="w-4 h-4 rounded text-emerald-500 focus:ring-0 bg-gray-800 border-gray-700 accent-emerald-500"
              />
              <div>
                <span className="text-xs font-semibold text-gray-200 block">
                  Fake TCP RST Injection (`-r 1+s`)
                </span>
                <span className="text-[10px] text-gray-500 block">
                  Resets middlebox connection tracking while destination ignores bad checksum.
                </span>
              </div>
            </label>
          </div>
        </div>

        {/* Test Blocked Sites */}
        <div className="bg-surface/60 border border-gray-800 rounded-xl p-5">
          <div className="flex items-center justify-between mb-3">
            <div>
              <h3 className="text-xs font-semibold text-gray-200">Quick Connectivity Probe</h3>
              <p className="text-[11px] text-gray-500">
                Verify whether Reddit, Steam, Discord, and Google are reachable right now.
              </p>
            </div>
            <button
              onClick={handleTestSites}
              disabled={testingSites}
              className="flex items-center space-x-1.5 px-3 py-1.5 rounded-lg bg-emerald-500/15 border border-emerald-500/40 text-xs font-semibold text-emerald-300 hover:bg-emerald-500/25 transition disabled:opacity-50"
            >
              <Activity className="w-3.5 h-3.5" />
              <span>{testingSites ? 'Testing...' : 'Test Blocked Sites'}</span>
            </button>
          </div>

          {siteResults && (
            <div className="grid grid-cols-2 sm:grid-cols-4 gap-2.5">
              {siteResults.map((r) => (
                <div
                  key={r.host}
                  className={`p-2.5 rounded-lg border text-xs ${
                    r.ok
                      ? 'bg-emerald-500/10 border-emerald-500/30 text-emerald-300'
                      : 'bg-red-500/10 border-red-500/30 text-red-300'
                  }`}
                >
                  <div className="flex items-center space-x-1.5 font-semibold">
                    {r.ok ? (
                      <CheckCircle2 className="w-3.5 h-3.5 shrink-0" />
                    ) : (
                      <XCircle className="w-3.5 h-3.5 shrink-0" />
                    )}
                    <span className="truncate">{r.host}</span>
                  </div>
                  <div className="text-[10px] opacity-80 mt-1 font-mono">
                    {r.status} · {r.latency_ms} ms
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>

        {/* Live CLI Preview */}
        <div className="bg-surface/90 border border-gray-800 rounded-xl p-4">
          <div className="flex items-center space-x-2 text-xs font-bold text-gray-400 mb-2">
            <Terminal className="w-4 h-4 text-emerald-400" />
            <span>Generated C Daemon Parameters</span>
          </div>
          <pre className="p-3 rounded-lg bg-black/60 border border-gray-800/80 font-mono text-xs text-emerald-400 overflow-x-auto select-all">
            {generatedCommand}
          </pre>
        </div>
      </div>
    </div>
  );
};
