// Muxloom Web SPA — Encrypted over IPv6 HTTP using pure-JS ChaCha20-Poly1305.
(function () {
  'use strict';

  const C = window.MuxloomCrypto;
  const STORAGE_KEY = 'muxloom_web_master_key_v1';

  // Standard 16-color + 256-color ANSI palette matching dark terminal aesthetics.
  const ANSI16 = [
    '#161b22', '#f87171', '#4ade80', '#fbbf24', '#60a5fa', '#c084fc', '#22d3ee', '#d1d5db',
    '#6b7280', '#fca5a5', '#86efac', '#fde047', '#93c5fd', '#d8b4fe', '#67e8f9', '#f9fafb',
  ];

  function ansiColor(code) {
    if (!code) return '';
    if (code[0] === '#') return code;
    if (code[0] === 'i') {
      const idx = parseInt(code.slice(1), 10);
      if (idx >= 0 && idx < 16) return ANSI16[idx];
      if (idx >= 16 && idx < 232) {
        const n = idx - 16;
        const r = Math.floor(n / 36);
        const g = Math.floor((n % 36) / 6);
        const b = n % 6;
        const ch = (v) => (v === 0 ? 0 : 55 + v * 40);
        return `rgb(${ch(r)},${ch(g)},${ch(b)})`;
      }
      if (idx >= 232 && idx <= 255) {
        const v = 8 + (idx - 232) * 10;
        return `rgb(${v},${v},${v})`;
      }
    }
    return '';
  }

  function escapeHtml(s) {
    return String(s)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;');
  }

  function truncatePathTail(path, max) {
    if (!path || path.length <= max) return path || '';
    const sep = path.includes('/') ? '/' : path.includes('\\') ? '\\' : null;
    if (!sep) return path.slice(0, max - 1) + '…';
    const parts = path.split(sep).filter(Boolean);
    if (!parts.length) return path;
    const last = parts[parts.length - 1];
    const avail = max - 2;
    if (last.length >= avail) return '…' + sep + last.slice(0, Math.max(1, avail - 1)) + '…';
    const kept = [last];
    let used = last.length;
    for (let i = parts.length - 2; i >= 0; i--) {
      if (used + parts[i].length + 1 > avail) break;
      kept.unshift(parts[i]);
      used += parts[i].length + 1;
    }
    return '…' + sep + kept.join(sep);
  }

  function formatBytes(n) {
    if (n < 1024) return `${n} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
    return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  }

  function formatTimeAgo(ms) {
    if (!ms) return '';
    const diff = Math.max(0, Math.floor((Date.now() - ms) / 1000));
    if (diff < 60) return `${diff}s ago`;
    if (diff < 3600) return `${Math.floor(diff / 60)}m ago`;
    if (diff < 86400) return `${Math.floor(diff / 3600)}h ago`;
    return `${Math.floor(diff / 86400)}d ago`;
  }

  function parentPath(p) {
    if (!p || p === '/') return '/';
    const clean = p.replace(/\/+$/, '');
    const idx = clean.lastIndexOf('/');
    return idx <= 0 ? '/' : clean.slice(0, idx);
  }

  function runtimeVisual(kind) {
    switch (kind) {
      case 'codex': return { glyph: '◉', name: 'Codex', color: 'var(--codex)' };
      case 'claude': return { glyph: '✻', name: 'Claude', color: 'var(--claude)' };
      case 'agy': return { glyph: '✦', name: 'Agy', color: 'var(--agy)' };
      case 'opencode': return { glyph: '◈', name: 'OpenCode', color: 'var(--opencode)' };
      case 'pi': return { glyph: 'π', name: 'Pi', color: 'var(--pi)' };
      default: return { glyph: '▣', name: 'Terminal', color: 'var(--green)' };
    }
  }

  // -------------------------------------------------------------------------
  // Encrypted Client (ChaCha20-Poly1305 RPC + Encrypted WebSocket)
  // -------------------------------------------------------------------------
  class EncryptedClient {
    constructor() {
      this.masterKey = null;
      this.sessionId = null;
      this.c2sKey = null;
      this.s2cKey = null;
      this.rpcSeq = 0;
      this.rpcQueue = Promise.resolve();
      this.timeOffsetMs = 0;
    }

    async fetchInfo() {
      const res = await fetch('/api/info', { cache: 'no-store' });
      if (!res.ok) throw new Error('Server unreachable');
      return await res.json();
    }

    async handshake(masterKeyBytes) {
      this.masterKey = masterKeyBytes;
      for (let attempt = 0; attempt < 2; attempt++) {
        const clientNonce = C.randomBytes(16);
        const reqPayload = JSON.stringify({
          hello: 'muxloom-web-v1',
          ts: Date.now() + this.timeOffsetMs,
          client_nonce: C.b64urlEncode(clientNonce),
        });
        const reqNonce = C.randomBytes(12);
        const sealed = C.aeadSeal(masterKeyBytes, reqNonce, 'muxloom-handshake-req', reqPayload);
        const body = C.concatBytes(reqNonce, sealed);

        const res = await fetch('/api/handshake', {
          method: 'POST',
          headers: { 'Content-Type': 'application/octet-stream' },
          body,
        });
        if (res.status === 409) {
          const data = await res.json().catch(() => ({}));
          if (data.server_time) {
            this.timeOffsetMs = data.server_time - Date.now();
            continue;
          }
        }
        if (!res.ok) {
          const err = await res.json().catch(() => ({ error: `HTTP ${res.status}` }));
          throw new Error(err.error || 'Authentication failed');
        }
        const env = new Uint8Array(await res.arrayBuffer());
        if (env.length < 28) throw new Error('Malformed handshake response');
        const resNonce = env.subarray(0, 12);
        const pt = C.aeadOpen(masterKeyBytes, resNonce, 'muxloom-handshake-res', env.subarray(12));
        const data = JSON.parse(C.decodeUtf8(pt));
        const serverNonce = C.b64urlDecode(data.server_nonce);
        const prk = C.hkdfExtract(C.concatBytes(clientNonce, serverNonce), masterKeyBytes);
        this.sessionId = data.session_id;
        this.c2sKey = C.hkdfExpand32(prk, 'muxloom-web-c2s');
        this.s2cKey = C.hkdfExpand32(prk, 'muxloom-web-s2c');
        this.rpcSeq = 0;
        return true;
      }
      throw new Error('Clock skew handshake failed');
    }

    rpc(method, params = {}) {
      const task = this.rpcQueue.then(() => this._sendRpc(method, params, true));
      this.rpcQueue = task.catch(() => {});
      return task;
    }

    async _sendRpc(method, params, canRetry) {
      if (!this.sessionId) throw new Error('Not authenticated');
      const seq = ++this.rpcSeq;
      const nonce = C.randomBytes(12);
      const aad = C.rpcAad('rpc-req', this.sessionId, seq);
      const plaintext = JSON.stringify({ method, params });
      const sealed = C.aeadSeal(this.c2sKey, nonce, aad, plaintext);
      const body = C.concatBytes(C.u64be(seq), nonce, sealed);

      const res = await fetch('/api/rpc', {
        method: 'POST',
        headers: {
          'Content-Type': 'application/octet-stream',
          'X-Muxloom-Session': this.sessionId,
        },
        body,
      });
      if (res.status === 401 && canRetry && this.masterKey) {
        await this.handshake(this.masterKey);
        return this._sendRpc(method, params, false);
      }
      if (!res.ok) {
        const err = await res.json().catch(() => ({ error: `HTTP ${res.status}` }));
        throw new Error(err.error || `HTTP ${res.status}`);
      }
      const env = new Uint8Array(await res.arrayBuffer());
      const resNonce = env.subarray(0, 12);
      const resAad = C.rpcAad('rpc-res', this.sessionId, seq);
      const pt = C.aeadOpen(this.s2cKey, resNonce, resAad, env.subarray(12));
      const payload = JSON.parse(C.decodeUtf8(pt));
      if (!payload.ok) throw new Error(payload.error || 'RPC failed');
      return payload.result;
    }

    openTerminalWs(onMessage, onState) {
      const wsNonce = C.randomBytes(16);
      const wnB64 = C.b64urlEncode(wsNonce);
      const wsC2s = C.hkdfExpand32(this.c2sKey, C.concatBytes(C.utf8('ws-c2s:'), wsNonce));
      const wsS2c = C.hkdfExpand32(this.s2cKey, C.concatBytes(C.utf8('ws-s2c:'), wsNonce));
      const sid = this.sessionId;
      let c2sSeq = 0;
      let s2cSeq = 0;

      const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
      const url = `${proto}//${location.host}/ws/terminal?sid=${encodeURIComponent(sid)}&wn=${encodeURIComponent(wnB64)}`;
      const ws = new WebSocket(url);
      ws.binaryType = 'arraybuffer';

      ws.onopen = () => onState('open');
      ws.onclose = () => onState('closed');
      ws.onerror = () => onState('error');
      ws.onmessage = (ev) => {
        try {
          const buf = new Uint8Array(ev.data);
          if (buf.length < 36) return;
          const seqBig = C.readU64be(buf, 0);
          if (seqBig <= BigInt(s2cSeq)) return;
          const nonce = buf.subarray(8, 20);
          const aad = C.concatBytes(C.utf8('ws-s2c:' + sid), buf.subarray(0, 8));
          const pt = C.aeadOpen(wsS2c, nonce, aad, buf.subarray(20));
          s2cSeq = Number(seqBig);
          onMessage(JSON.parse(C.decodeUtf8(pt)));
        } catch (err) {
          console.error('WS decrypt error:', err);
        }
      };

      return {
        send(obj) {
          if (ws.readyState !== WebSocket.OPEN) return false;
          const seq = ++c2sSeq;
          const nonce = C.randomBytes(12);
          const aad = C.rpcAad('ws-c2s', sid, seq);
          const sealed = C.aeadSeal(wsC2s, nonce, aad, JSON.stringify(obj));
          ws.send(C.concatBytes(C.u64be(seq), nonce, sealed));
          return true;
        },
        close() {
          try { ws.close(); } catch (_) {}
        },
      };
    }
  }

  // -------------------------------------------------------------------------
  // Application State
  // -------------------------------------------------------------------------
  const client = new EncryptedClient();
  const state = {
    info: null,
    unlocked: false,
    authError: '',
    unlocking: false,
    tab: 'agents', // agents | machines | files | board
    snapshot: null,
    machineFilter: 'all',
    agentSearch: '',
    showArchived: false,
    foldedParents: new Set(),

    // Active terminal workspace
    activeSession: null, // { target_id, id, label, kind, path, profile }
    ws: null,
    wsStatus: 'disconnected',
    termRows: [],
    termCols: 60,
    termCursor: { x: 0, y: 0, v: false },
    termScrollback: 0,
    termOffset: 0,
    termAlt: false,
    termMouse: false,
    termFontSize: 13,
    termMode: 'compose', // compose | direct
    termHistoryText: null,
    termHistoryRows: null,
    termHistoryOffset: 0,
    termHistoryOldest: null,
    termHistoryPending: false,
    sentTermCols: 0,
    sentTermRows: 0,
    directInputBuf: '',
    directInputTimer: null,

    // Files & directory caches (stale-while-revalidate for weak networks)
    dirCache: new Map(),
    filesCache: new Map(),

    // Files browser
    filesTarget: 'local',
    filesPath: '',
    filesEntries: [],
    filesLoading: false,
    filesError: '',
    filesQuery: '',
    filePreview: null,

    // Board & Approvals
    boardTab: 'notes', // notes | approvals
    boardScope: 'all',
    boardQuery: '',
    boardMessages: [],
    boardLoading: false,
    approvals: [],

    // Active modal
    modal: null,
    toast: '',
    toastTimer: null,
    pollTimer: null,
  };

  function showToast(msg) {
    state.toast = msg;
    if (state.toastTimer) clearTimeout(state.toastTimer);
    renderToast();
    state.toastTimer = setTimeout(() => {
      state.toast = '';
      renderToast();
    }, 2600);
  }

  function renderToast() {
    let el = document.querySelector('.toast');
    if (!state.toast) {
      if (el) el.remove();
      return;
    }
    if (!el) {
      el = document.createElement('div');
      el.className = 'toast';
      document.body.appendChild(el);
    }
    el.textContent = state.toast;
  }

  // -------------------------------------------------------------------------
  // Boot & Authentication
  // -------------------------------------------------------------------------
  async function boot() {
    try {
      state.info = await client.fetchInfo();
    } catch (err) {
      state.authError = 'Could not reach Muxloom server: ' + err.message;
      render();
      return;
    }

    // Check URL #k=<base64url> fragment (never sent to server!)
    let keyB64 = null;
    if (location.hash && location.hash.length > 1) {
      const params = new URLSearchParams(location.hash.slice(1));
      const k = params.get('k');
      if (k) {
        keyB64 = k;
        try { localStorage.setItem(STORAGE_KEY, k); } catch (_) {}
        try { history.replaceState(null, '', location.pathname + location.search); } catch (_) {}
      }
    }
    if (!keyB64) {
      try { keyB64 = localStorage.getItem(STORAGE_KEY); } catch (_) {}
    }

    if (keyB64) {
      try {
        const keyBytes = C.b64urlDecode(keyB64);
        if (keyBytes.length === 32) {
          state.unlocking = true;
          render();
          await client.handshake(keyBytes);
          onUnlocked();
          return;
        }
      } catch (err) {
        try { localStorage.removeItem(STORAGE_KEY); } catch (_) {}
        state.authError = 'Saved key rejected (' + err.message + '). Please unlock again.';
      }
    }
    state.unlocking = false;
    render();
  }

  async function submitUnlock(secret, remember) {
    if (!secret.trim()) {
      state.authError = 'Please enter the access key or password.';
      render();
      return;
    }
    state.unlocking = true;
    state.authError = '';
    render();
    // Yield a frame so spinner/disabled button paints before PBKDF2 runs.
    await new Promise((r) => setTimeout(r, 20));
    try {
      let masterKey = null;
      const trimmed = secret.trim();
      // If user pasted a 32-byte base64url key (43 chars), try it directly first.
      if (trimmed.length >= 42 && trimmed.length <= 44 && /^[A-Za-z0-9\-_=]+$/.test(trimmed)) {
        try {
          const decoded = C.b64urlDecode(trimmed);
          if (decoded.length === 32) masterKey = decoded;
        } catch (_) {}
      }
      if (!masterKey && state.info && state.info.auth === 'password') {
        const salt = C.b64urlDecode(state.info.salt);
        masterKey = C.pbkdf2HmacSha256_32(secret, salt, state.info.iterations || 100000);
      }
      if (!masterKey) {
        throw new Error('Expected a 43-character access key (or password in password mode)');
      }
      await client.handshake(masterKey);
      if (remember) {
        try { localStorage.setItem(STORAGE_KEY, C.b64urlEncode(masterKey)); } catch (_) {}
      }
      onUnlocked();
    } catch (err) {
      state.unlocking = false;
      state.authError = err.message || 'Unlock failed';
      render();
    }
  }

  function onUnlocked() {
    state.unlocked = true;
    state.unlocking = false;
    state.authError = '';
    refreshSnapshot();
    if (state.pollTimer) clearInterval(state.pollTimer);
    state.pollTimer = setInterval(() => {
      if (state.unlocked && !document.hidden) refreshSnapshot(true);
    }, 3500);
    render();
  }

  async function logout() {
    closeTerminalWs();
    try { await client.rpc('logout'); } catch (_) {}
    try { localStorage.removeItem(STORAGE_KEY); } catch (_) {}
    if (state.pollTimer) clearInterval(state.pollTimer);
    client.masterKey = null;
    client.sessionId = null;
    state.unlocked = false;
    state.activeSession = null;
    state.modal = null;
    render();
  }

  async function refreshSnapshot(silent = false) {
    try {
      const snap = await client.rpc('snapshot');
      state.snapshot = snap;
      // Keep active session metadata fresh
      if (state.activeSession) {
        const found = snap.sessions.find(
          (s) => s.id === state.activeSession.id && s.target_id === state.activeSession.target_id
        );
        if (found) state.activeSession = found;
      }
      if (!state.activeSession && !state.modal) render();
      else if (state.activeSession) updateTerminalHeaderMeta();
    } catch (err) {
      if (!silent) showToast('Refresh error: ' + err.message);
    }
  }

  // -------------------------------------------------------------------------
  // Terminal Workspace & WebSocket
  // -------------------------------------------------------------------------
  function closeTerminalWs() {
    if (state.ws) {
      state.ws.close();
      state.ws = null;
    }
    state.wsStatus = 'disconnected';
  }

  function openSession(session) {
    state.activeSession = session;
    state.termRows = [];
    state.termOffset = 0;
    state.termScrollback = 0;
    state.termAlt = false;
    state.termMouse = false;
    state.termHistoryText = null;
    state.termHistoryRows = null;
    state.termHistoryOffset = 0;
    state.termHistoryOldest = null;
    state.termHistoryPending = false;
    state.modal = null;
    render();
    requestAnimationFrame(() => connectActiveTerminal());
  }

  function measureTerminalGrid() {
    const wrap = document.querySelector('.term-viewport-wrap');
    if (!wrap) return { cols: 48, rows: 24 };
    const probe = document.createElement('span');
    probe.style.cssText = `position:absolute;visibility:hidden;font-family:var(--font-mono);font-size:${state.termFontSize}px;line-height:1.32;white-space:pre;`;
    probe.textContent = 'MMMMMMMMMM';
    wrap.appendChild(probe);
    const rect = probe.getBoundingClientRect();
    probe.remove();
    const charW = rect.width > 0 ? rect.width / 10 : state.termFontSize * 0.6;
    const lineH = rect.height > 0 ? rect.height : state.termFontSize * 1.32;
    const cols = Math.max(24, Math.min(200, Math.floor((wrap.clientWidth - 16) / charW)));
    const rows = Math.max(8, Math.min(100, Math.floor((wrap.clientHeight - 12) / lineH)));
    return { cols, rows };
  }

  function connectActiveTerminal() {
    closeTerminalWs();
    const s = state.activeSession;
    if (!s) return;
    if (s.dead) {
      // Archived session: load captured text preview
      state.wsStatus = 'archived';
      client.rpc('agent.screen', { target: s.target_id, session_id: s.id, lines: 250 })
        .then((res) => {
          state.termHistoryText = res.text || '(No recorded output)';
          renderTerminalScreen();
        })
        .catch((err) => showToast(err.message));
      return;
    }
    const { cols, rows } = measureTerminalGrid();
    state.termCols = cols;
    state.sentTermCols = cols;
    state.sentTermRows = rows;
    state.wsStatus = 'connecting';
    updateTerminalHeaderMeta();

    state.ws = client.openTerminalWs(
      (msg) => {
        if (msg.type === 'frame') {
          if (msg.full) {
            state.termRows = msg.rows || [];
          } else if (msg.patches) {
            for (const [k, v] of Object.entries(msg.patches)) {
              state.termRows[Number(k)] = v;
            }
          }
          state.termCols = msg.cols || state.termCols;
          state.termCursor = msg.cursor || state.termCursor;
          state.termScrollback = msg.scrollback || 0;
          state.termOffset = msg.offset || 0;
          state.termAlt = !!msg.alt;
          state.termMouse = !!msg.mouse;
          if (state.termHistoryOffset === 0) {
            state.termHistoryOldest = null;
          }
          renderTerminalScreen();
        } else if (msg.type === 'history') {
          state.termHistoryPending = false;
          if (typeof msg.oldest === 'number') {
            state.termHistoryOldest = msg.oldest;
          } else if (msg.more_history === false && typeof msg.offset === 'number') {
            state.termHistoryOldest = msg.offset;
          }
          if (state.termHistoryOldest === 0) {
            state.termHistoryRows = null;
            state.termHistoryText = null;
            state.termHistoryOffset = 0;
            showToast('This terminal has no older scrollback');
            renderTerminalScreen();
            return;
          }
          if (typeof msg.offset === 'number') {
            state.termHistoryOffset = msg.offset;
          }
          if (Array.isArray(msg.rows) && msg.rows.length > 0) {
            state.termHistoryRows = msg.rows;
            state.termHistoryText = null;
          } else {
            state.termHistoryRows = null;
            state.termHistoryText = msg.text || '';
          }
          renderTerminalScreen();
        } else if (msg.type === 'closed') {
          const closedId = s.id;
          state.wsStatus = 'closed';
          updateTerminalHeaderMeta();
          Promise.resolve(refreshSnapshot(true)).then(() => {
            if (
              state.activeSession &&
              state.activeSession.id === closedId &&
              !state.activeSession.dead &&
              state.wsStatus === 'closed'
            ) {
              connectActiveTerminal();
            } else {
              showToast('Session ended');
            }
          });
        } else if (msg.type === 'error') {
          showToast(msg.message || 'Terminal error');
        }
      },
      (wsState) => {
        state.wsStatus = wsState;
        updateTerminalHeaderMeta();
        if (wsState === 'open' && state.activeSession && state.ws) {
          const grid = measureTerminalGrid();
          state.sentTermCols = grid.cols;
          state.sentTermRows = grid.rows;
          state.ws.send({
            type: 'attach',
            target: state.activeSession.target_id,
            session_id: state.activeSession.id,
            cols: grid.cols,
            rows: grid.rows,
          });
        }
      }
    );
  }

  function resizeActiveTerminal() {
    if (!state.activeSession || !state.ws || state.wsStatus !== 'open') return;
    const { cols, rows } = measureTerminalGrid();
    if (cols !== state.sentTermCols || rows !== state.sentTermRows) {
      state.sentTermCols = cols;
      state.sentTermRows = rows;
      state.ws.send({ type: 'resize', cols, rows });
    }
  }

  function activeHistoryOffset() {
    return state.termHistoryOffset > 0 ? state.termHistoryOffset : state.termOffset;
  }

  function termOwnsLivePaging() {
    return state.termAlt || (state.termMouse && state.termScrollback <= 0);
  }

  function jumpTerminalToLive() {
    state.termHistoryText = null;
    state.termHistoryRows = null;
    state.termHistoryOffset = 0;
    state.termHistoryPending = false;
    state.termOffset = 0;
    if (state.ws) state.ws.send({ type: 'scroll', offset: 0 });
    renderTerminalScreen();
  }

  function scrollTerminalHistoryBy(delta) {
    if (!state.ws || !state.activeSession || state.activeSession.dead) return;
    const cur = activeHistoryOffset();
    let next = Math.max(0, cur + delta);
    if (delta > 0 && state.termHistoryOldest !== null && next > state.termHistoryOldest) {
      next = state.termHistoryOldest;
      if (state.termHistoryOldest === 0) {
        showToast('This terminal has no older scrollback');
        return;
      }
    }
    if (next === cur) return;
    if (next === 0) {
      jumpTerminalToLive();
      return;
    }
    if (next <= state.termScrollback) {
      state.termHistoryRows = null;
      state.termHistoryText = null;
      state.termHistoryOffset = 0;
      state.termHistoryPending = false;
      state.termOffset = next;
      state.ws.send({ type: 'scroll', offset: next });
      renderTerminalScreen();
      return;
    }
    state.termHistoryOffset = next;
    updateTerminalHeaderMeta();
    updateLiveFab();
    if (!state.termHistoryPending) {
      state.termHistoryPending = true;
      const viewRows = Math.max(8, state.sentTermRows || state.termRows.length || 28);
      state.ws.send({ type: 'history', offset: next, lines: viewRows });
    }
  }

  function updateTerminalHeaderMeta() {
    const dot = document.getElementById('term-conn-badge');
    if (!dot || !state.activeSession) return;
    const histOff = activeHistoryOffset();
    if (histOff > 0) {
      dot.className = 'tag attention';
      dot.textContent = `↑${histOff}`;
    } else if (state.wsStatus === 'open') {
      dot.className = 'tag working';
      dot.textContent = state.activeSession.needs_attention ? 'waiting' : state.activeSession.working ? 'working' : 'live';
    } else {
      dot.className = 'tag';
      dot.textContent = state.wsStatus;
    }
  }

  function renderSpanHtml(span) {
    if (typeof span === 'string') return escapeHtml(span);
    const [text, fg, bg, flags] = span;
    const inv = (flags & 8) !== 0;
    let f = ansiColor(inv ? bg : fg);
    let b = ansiColor(inv ? fg : bg);
    if (inv && !f) f = '#090d12';
    if (inv && !b) b = '#e6edf3';
    const styles = [];
    if (f) styles.push(`color:${f}`);
    if (b) styles.push(`background:${b}`);
    if (flags & 1) styles.push('font-weight:700');
    if (flags & 2) styles.push('font-style:italic');
    if (flags & 16) styles.push('opacity:0.6');
    const dec = [];
    if (flags & 4) dec.push('underline');
    if (flags & 32) dec.push('line-through');
    if (dec.length) styles.push(`text-decoration:${dec.join(' ')}`);
    if (!styles.length) return escapeHtml(text);
    return `<span style="${styles.join(';')}">${escapeHtml(text)}</span>`;
  }

  function renderTerminalScreen() {
    const screen = document.getElementById('term-screen');
    if (!screen) return;
    screen.style.fontSize = `${state.termFontSize}px`;
    if (state.termHistoryRows !== null && state.termHistoryOffset > 0) {
      const html = state.termHistoryRows.map((row) => {
        const lineHtml = Array.isArray(row) ? row.map(renderSpanHtml).join('') : '';
        return `<div class="term-line">${lineHtml || ' '}</div>`;
      }).join('');
      screen.innerHTML = html || '<div class="empty-state">Loading history…</div>';
      updateTerminalHeaderMeta();
      updateLiveFab();
      return;
    }
    if (state.termHistoryText !== null) {
      screen.innerHTML = `<div style="white-space:pre-wrap;color:var(--text)">${escapeHtml(state.termHistoryText)}</div>`;
      updateTerminalHeaderMeta();
      updateLiveFab();
      return;
    }
    const { x: cx, y: cy, v: cv } = state.termCursor;
    const html = state.termRows.map((row, rowIdx) => {
      let lineHtml = Array.isArray(row) ? row.map(renderSpanHtml).join('') : '';
      if (cv && rowIdx === cy) {
        // Place visible cursor block on active line.
        const plainLen = (Array.isArray(row) ? row.map((s) => (typeof s === 'string' ? s : s[0])).join('') : '').length;
        if (cx >= plainLen) {
          lineHtml += ' '.repeat(Math.max(0, cx - plainLen)) + '<span class="term-cursor"> </span>';
        }
      }
      return `<div class="term-line">${lineHtml || ' '}</div>`;
    }).join('');
    screen.innerHTML = html || '<div class="empty-state">Connecting to session…</div>';
    updateTerminalHeaderMeta();
    updateLiveFab();
  }

  function updateLiveFab() {
    const wrap = document.querySelector('.term-viewport-wrap');
    if (!wrap) return;
    let fab = document.getElementById('term-live-fab');
    const histOff = activeHistoryOffset();
    if (histOff > 0 || state.termHistoryText !== null) {
      if (!fab) {
        fab = document.createElement('button');
        fab.id = 'term-live-fab';
        fab.className = 'term-live-fab';
        fab.onclick = () => jumpTerminalToLive();
        wrap.appendChild(fab);
      }
      fab.textContent = histOff > 0 ? `↓ Live (↑${histOff})` : '↓ Back to Live';
    } else if (fab) {
      fab.remove();
    }
  }

  function flushDirectInput() {
    if (state.directInputTimer) {
      clearTimeout(state.directInputTimer);
      state.directInputTimer = null;
    }
    if (state.directInputBuf && state.ws) {
      const payload = state.directInputBuf;
      state.directInputBuf = '';
      state.ws.send({ type: 'input', data: payload });
    } else {
      state.directInputBuf = '';
    }
  }

  function queueDirectInput(chunk) {
    if (!chunk || !state.ws) return;
    state.directInputBuf += chunk;
    if (state.directInputBuf.length >= 32) {
      flushDirectInput();
      return;
    }
    if (!state.directInputTimer) {
      state.directInputTimer = setTimeout(flushDirectInput, 16);
    }
  }

  function sendTermKey(name) {
    if (!state.ws) return;
    flushDirectInput();
    state.ws.send({ type: 'key', key: name });
  }

  function sendComposer(withEnter) {
    const ta = document.getElementById('term-composer-input');
    if (!ta || !state.ws) return;
    const text = ta.value;
    if (withEnter) {
      ta.value = '';
      ta.style.height = '38px';
      if (text.length > 0) {
        // Single WebSocket packet: server pastes + settles + submits Enter
        // atomically next to the bridge, eliminating extra client RTTs on weak networks.
        state.ws.send({ type: 'submit', text });
      } else {
        state.ws.send({ type: 'key', key: 'Enter' });
      }
      return;
    }
    if (text.length > 0) {
      if (text.includes('\n')) state.ws.send({ type: 'paste', text });
      else state.ws.send({ type: 'input', data: text });
      ta.value = '';
      ta.style.height = '38px';
    }
  }

  function normCachePath(p) {
    const t = String(p || '').trim();
    if (!t) return '.';
    if (t === '/') return '/';
    return t.replace(/\/+$/, '');
  }

  async function fetchDirsCached(target, path, onUpdate) {
    const key = `${target}:${normCachePath(path)}`;
    const cached = state.dirCache.get(key);
    if (cached && onUpdate) {
      onUpdate(cached, true);
    }
    const res = await client.rpc('files.dirs', { target, path: path || '' });
    const entry = { path: res.path, directories: res.directories || [] };
    state.dirCache.set(key, entry);
    state.dirCache.set(`${target}:${normCachePath(res.path)}`, entry);
    if (onUpdate) {
      onUpdate(entry, false);
    }
    return entry;
  }

  // -------------------------------------------------------------------------
  // Files Browser & Board Loaders
  // -------------------------------------------------------------------------
  async function loadFiles(target, path) {
    state.filesTarget = target || state.filesTarget || 'local';
    const key = `${state.filesTarget}:${normCachePath(path || state.filesPath)}`;
    const cached = state.filesCache.get(key);
    state.filesError = '';
    state.filePreview = null;
    if (cached) {
      state.filesPath = cached.path;
      state.filesEntries = cached.entries;
      state.filesLoading = false;
    } else {
      state.filesLoading = true;
    }
    render();
    try {
      const res = await client.rpc('files.list', { target: state.filesTarget, path: path || '' });
      const entry = { path: res.path, entries: res.entries || [] };
      state.filesCache.set(key, entry);
      state.filesCache.set(`${state.filesTarget}:${normCachePath(res.path)}`, entry);
      const dirsOnly = entry.entries.filter((e) => e.kind === 'directory').map((e) => e.name);
      state.dirCache.set(`${state.filesTarget}:${normCachePath(res.path)}`, {
        path: res.path,
        directories: dirsOnly,
      });
      state.filesPath = entry.path;
      state.filesEntries = entry.entries;
    } catch (err) {
      if (!cached) state.filesError = err.message;
    } finally {
      state.filesLoading = false;
      render();
    }
  }

  async function searchFiles(pattern) {
    if (!pattern.trim()) return loadFiles(state.filesTarget, state.filesPath);
    state.filesLoading = true;
    state.filesError = '';
    render();
    try {
      const res = await client.rpc('files.search', {
        target: state.filesTarget,
        path: state.filesPath,
        pattern: pattern.trim(),
      });
      state.filesEntries = res.entries || [];
    } catch (err) {
      state.filesError = err.message;
    } finally {
      state.filesLoading = false;
      render();
    }
  }

  async function previewFile(path) {
    state.filesLoading = true;
    state.filesError = '';
    render();
    try {
      state.filePreview = await client.rpc('files.preview', { target: state.filesTarget, path });
    } catch (err) {
      state.filesError = err.message;
    } finally {
      state.filesLoading = false;
      render();
    }
  }

  async function downloadFile(path) {
    showToast('Decrypting & downloading…');
    try {
      const res = await client.rpc('files.download', { target: state.filesTarget, path });
      const raw = atob(res.data_b64);
      const bytes = new Uint8Array(raw.length);
      for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
      const blob = new Blob([bytes]);
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = res.filename || 'file';
      a.click();
      setTimeout(() => URL.revokeObjectURL(url), 5000);
      showToast(`Downloaded ${res.filename}`);
    } catch (err) {
      showToast('Download failed: ' + err.message);
    }
  }

  async function loadBoard() {
    state.boardLoading = true;
    render();
    try {
      const [notes, appr] = await Promise.all([
        client.rpc('board.list', { scope: state.boardScope, query: state.boardQuery }),
        client.rpc('approvals.list'),
      ]);
      state.boardMessages = notes.messages || [];
      state.approvals = appr.approvals || [];
    } catch (err) {
      showToast('Board error: ' + err.message);
    } finally {
      state.boardLoading = false;
      render();
    }
  }

  // -------------------------------------------------------------------------
  // Modals: Launch, Temporal, Profiles, Action Sheet, Rename, Path Picker
  // -------------------------------------------------------------------------
  function enabledMachines() {
    return (state.snapshot?.machines || []).filter((m) => m.enabled);
  }

  function formatResetCountdown(iso) {
    if (!iso) return null;
    const ms = Date.parse(iso);
    if (!Number.isFinite(ms)) return null;
    const rem = Math.max(0, Math.floor((ms - Date.now()) / 1000));
    if (rem === 0) return 'now';
    if (rem < 60) return '<1m';
    if (rem < 3600) return `${Math.floor(rem / 60)}m`;
    if (rem < 86400) {
      const h = Math.floor(rem / 3600);
      const m = Math.floor((rem % 3600) / 60);
      return m === 0 ? `${h}h` : `${h}h${m}m`;
    }
    const d = Math.floor(rem / 86400);
    const h = Math.floor((rem % 86400) / 3600);
    return h === 0 ? `${d}d` : `${d}d${h}h`;
  }

  function formatProfileUsage(usage, detailed = false) {
    if (!usage) return null;
    const nums = (arr) => arr.filter((v) => typeof v === 'number');
    const fiveH = nums([usage.gemini_5h_pct, usage.third_party_5h_pct]);
    const wk = nums([usage.gemini_weekly_pct, usage.third_party_weekly_pct]);
    const h = fiveH.length ? Math.min(...fiveH) : null;
    const w = wk.length ? Math.min(...wk) : null;
    const all = nums([h, w]);
    if (!all.length) return null;
    const eff = Math.min(...all);
    const hCd = detailed ? formatResetCountdown(usage.five_hour_reset_time) : null;
    const wCd = detailed ? formatResetCountdown(usage.weekly_reset_time) : null;
    const legCd = (detailed && !hCd && !wCd) ? formatResetCountdown(usage.reset_time) : null;
    const fmtH = (v) => hCd ? `${v}% 5h (${hCd})` : `${v}% 5h`;
    const fmtW = (v) => wCd ? `${v}% wk (${wCd})` : `${v}% wk`;
    let text = '';
    if (h != null && w != null) {
      text = (h === w && !hCd && !wCd) ? `${h}%` : `${fmtH(h)} · ${fmtW(w)}`;
    } else if (h != null) {
      text = fmtH(h);
    } else {
      text = fmtW(w);
    }
    if (legCd) text += ` (${legCd})`;
    const cls = eff <= 10 ? 'danger' : eff <= 35 ? 'attention' : 'working';
    return { text, eff, cls };
  }

  function defaultProfileSelection(res) {
    const profiles = res.profiles || [];
    if (res.auto_active && res.can_load_balance) return 'auto';
    const active = profiles.find((p) => p.active);
    if (active) return active.name;
    return profiles[0]?.name || 'default';
  }

  function autoLbOptionLabel(rec) {
    if (!rec) return '⚡ Auto (Load Balance)';
    const pct = rec.effective_pct != null ? ` ${rec.effective_pct}%` : '';
    return `⚡ Auto (Load Balance → ${rec.name}${pct})`;
  }

  async function openLaunchModal(opts = {}) {
    const machines = enabledMachines();
    if (!machines.length) {
      showToast('Enable a machine first in Machines tab');
      return;
    }
    const target = opts.target || (state.machineFilter !== 'all' ? state.machineFilter : machines[0].id);
    const m = machines.find((x) => x.id === target) || machines[0];
    const runtimes = m.runtimes?.length ? m.runtimes : ['codex', 'claude', 'agy', 'terminal'];
    const recentOnTarget = (state.snapshot?.sessions || [])
      .filter((s) => s.target_id === m.id && !s.temporary && s.path)
      .sort((a, b) => (b.used_at || b.created_at || 0) - (a.used_at || a.created_at || 0));
    const seededPath = opts.path || (recentOnTarget[0]?.path || state.dirCache.get(`${m.id}:.`)?.path || '');
    state.modal = {
      type: 'launch',
      temporary: !!opts.temporary,
      target: m.id,
      kind: opts.kind || (runtimes.includes('agy') ? 'agy' : runtimes[0]),
      path: seededPath,
      label: '',
      profile: '',
      profiles: [],
      canLoadBalance: false,
      autoActive: false,
      recommended: null,
      resumes: null,
      selectedResume: '',
      browsingDirs: null,
      busy: false,
      error: '',
    };
    render();
    if (!opts.temporary) {
      fetchDirsCached(m.id, seededPath, (entry) => {
        if (state.modal?.type === 'launch' && state.modal.target === m.id && !state.modal.path) {
          state.modal.path = entry.path;
          render();
        }
      }).catch(() => {});
    }
    loadLaunchProfiles(m.id);
  }

  async function loadLaunchProfiles(target) {
    try {
      const res = await client.rpc('profiles.list', { target });
      if (state.modal?.type === 'launch' && state.modal.target === target) {
        state.modal.profiles = res.profiles || [];
        state.modal.canLoadBalance = !!res.can_load_balance;
        state.modal.autoActive = !!res.auto_active;
        state.modal.recommended = res.recommended || null;
        if (!state.modal.profile || (state.modal.profile === 'auto' && !state.modal.canLoadBalance)) {
          state.modal.profile = defaultProfileSelection(res);
        }
        render();
      }
    } catch (_) {}
  }

  function liveAgySubagentCount(targetId, rootId) {
    const sessions = state.snapshot?.sessions || [];
    const visited = new Set([rootId]);
    const queue = [rootId];
    let count = 0;
    while (queue.length) {
      const pid = queue.shift();
      for (const s of sessions) {
        if (s.target_id === targetId && s.parent === pid && !visited.has(s.id)) {
          visited.add(s.id);
          if (!s.dead && s.kind === 'agy') count += 1;
          queue.push(s.id);
        }
      }
    }
    return count;
  }

  function archivedSubagentCount(targetId, rootId) {
    const sessions = state.snapshot?.sessions || [];
    const visited = new Set([rootId]);
    const queue = [rootId];
    let count = 0;
    while (queue.length) {
      const pid = queue.shift();
      for (const s of sessions) {
        if (s.target_id === targetId && s.parent === pid && !visited.has(s.id)) {
          visited.add(s.id);
          if (s.dead && s.kind !== 'terminal' && !s.temporary) count += 1;
          queue.push(s.id);
        }
      }
    }
    return count;
  }

  function buildSessionTreeRows(list) {
    const ids = new Set(list.map((s) => s.id));
    const children = new Map();
    const roots = [];
    for (const s of list) {
      if (s.parent && s.parent !== s.id && ids.has(s.parent)) {
        if (!children.has(s.parent)) children.set(s.parent, []);
        children.get(s.parent).push(s);
      } else {
        roots.push(s);
      }
    }
    const rows = [];
    const seen = new Set();
    const visit = (node, isChild) => {
      if (seen.has(node.id)) return;
      seen.add(node.id);
      rows.push(isChild ? { ...node, _isChild: true } : node);
      for (const child of children.get(node.id) || []) {
        visit(child, true);
      }
    };
    for (const r of roots) visit(r, false);
    for (const s of list) {
      if (!seen.has(s.id)) visit(s, false);
    }
    return rows;
  }

  function formatResumeSubagentToast(res, fallback) {
    const n = res?.resumed_subagents || 0;
    const fails = Array.isArray(res?.subagent_failures) ? res.subagent_failures : [];
    if (n > 0 && fails.length > 0) {
      return `Resumed with ${n} subagent${n === 1 ? '' : 's'} (${fails.length} failed)`;
    }
    if (n > 0) {
      return `Resumed with ${n} subagent${n === 1 ? '' : 's'}`;
    }
    if (fails.length > 0) {
      return `Resumed (${fails.length} subagent${fails.length === 1 ? '' : 's'} failed)`;
    }
    return fallback;
  }

  let profilesRefreshTimer = null;
  function stopProfilesRefreshTimer() {
    if (profilesRefreshTimer) {
      clearInterval(profilesRefreshTimer);
      profilesRefreshTimer = null;
    }
  }

  async function refreshViewedProfiles(force = true) {
    if (state.modal?.type !== 'profiles' || state.modal.refreshing || state.modal.loading) return;
    const target = state.modal.target;
    state.modal.refreshing = true;
    const editingInput = () => {
      const el = document.activeElement;
      return !!(el && (el.id === 'prof-new-name' || (el.dataset && el.dataset.profRenInput)));
    };
    if (!editingInput()) render();
    try {
      const res = await client.rpc('profiles.list', { target, refresh: force });
      if (state.modal?.type === 'profiles' && state.modal.target === target) {
        state.modal.profiles = res.profiles || [];
        state.modal.canLoadBalance = !!res.can_load_balance;
        state.modal.autoActive = !!res.auto_active;
        state.modal.recommended = res.recommended || null;
        state.modal.refreshing = false;
        if (!editingInput()) render();
      }
    } catch (_) {
      if (state.modal?.type === 'profiles' && state.modal.target === target) {
        state.modal.refreshing = false;
        if (!editingInput()) render();
      }
    }
  }

  async function openProfilesModal(target, session = null) {
    if (session && session.parent) {
      showToast('Subagents follow their main agent — switch the main agent instead');
      return;
    }
    stopProfilesRefreshTimer();
    const subagentCount = session ? liveAgySubagentCount(target, session.id) : 0;
    state.modal = {
      type: 'profiles',
      target,
      session,
      subagentCount,
      profiles: [],
      canLoadBalance: false,
      autoActive: false,
      recommended: null,
      loading: true,
      refreshing: false,
      creating: false,
      newName: '',
      error: '',
    };
    render();
    profilesRefreshTimer = setInterval(() => {
      if (state.modal?.type !== 'profiles') {
        stopProfilesRefreshTimer();
        return;
      }
      refreshViewedProfiles(true);
    }, 20000);
    try {
      const res = await client.rpc('profiles.list', { target, refresh: true });
      if (state.modal?.type === 'profiles' && state.modal.target === target) {
        state.modal.profiles = res.profiles || [];
        state.modal.canLoadBalance = !!res.can_load_balance;
        state.modal.autoActive = !!res.auto_active;
        state.modal.recommended = res.recommended || null;
        state.modal.loading = false;
        render();
      }
    } catch (err) {
      if (state.modal?.type === 'profiles' && state.modal.target === target) {
        state.modal.error = err.message;
        state.modal.loading = false;
        render();
      }
    }
  }

  // -------------------------------------------------------------------------
  // Rendering
  // -------------------------------------------------------------------------
  function render() {
    const root = document.getElementById('app');
    if (!state.unlocked) {
      root.innerHTML = renderLockScreen();
      bindLockEvents();
      return;
    }
    if (state.activeSession) {
      root.innerHTML = renderTerminalWorkspace() + renderModalHtml();
      bindTerminalEvents();
      bindModalEvents();
      renderTerminalScreen();
      return;
    }
    root.innerHTML = `
      <div class="shell">
        ${renderTopbar()}
        <div class="main-scroll" id="main-scroll">
          ${state.tab === 'agents' ? renderAgentsView() : ''}
          ${state.tab === 'machines' ? renderMachinesView() : ''}
          ${state.tab === 'files' ? renderFilesView() : ''}
          ${state.tab === 'board' ? renderBoardView() : ''}
        </div>
        ${renderBottomNav()}
      </div>
      ${renderModalHtml()}
    `;
    bindMainEvents();
    bindModalEvents();
  }

  function renderLockScreen() {
    const isPw = state.info?.auth === 'password';
    return `
      <div class="lock-screen">
        <div class="lock-card">
          <div class="brand-badge">
            <span class="brand-pill">MUXLOOM</span>
            <span>Web</span>
          </div>
          <div class="e2e-pill">🔒 ChaCha20-Poly1305 End-to-End Encrypted</div>
          <p style="margin:0 0 8px;color:var(--muted);font-size:13px;">
            ${isPw
              ? 'Enter your Muxloom Web password (or paste the 43-char access key). Keys never cross HTTP in plaintext.'
              : 'Scan the QR code from your terminal or paste the 43-char access key to unlock.'}
          </p>
          <form id="unlock-form">
            <label class="field-label">${isPw ? 'Password or Access Key' : 'Access Key'}</label>
            <input id="unlock-secret" class="input" type="password" autocomplete="current-password"
              placeholder="${isPw ? 'Enter password…' : 'Paste access key…'}" autofocus>
            <label class="checkbox-row">
              <input id="unlock-remember" type="checkbox" checked>
              Remember key on this device
            </label>
            ${state.authError ? `<div class="error-box">${escapeHtml(state.authError)}</div>` : ''}
            <button type="submit" class="btn btn-primary btn-block" ${state.unlocking ? 'disabled' : ''}>
              ${state.unlocking ? 'Deriving key & authenticating…' : 'Unlock Muxloom'}
            </button>
          </form>
        </div>
      </div>
    `;
  }

  function renderTopbar() {
    const snap = state.snapshot;
    const titles = {
      agents: 'Agents',
      machines: 'Machines',
      files: 'Files',
      board: state.boardTab === 'approvals' ? 'Approvals' : 'Talk Board',
    };
    const host = snap?.hostname ? `<span class="topbar-sub"> · ${escapeHtml(snap.hostname)}</span>` : '';
    let actions = '';
    if (state.tab === 'agents') {
      actions = `
        <button class="icon-btn accent" id="btn-new-agent">+ New</button>
        <button class="icon-btn" id="btn-new-tmp">Tmp</button>
        <button class="icon-btn" id="btn-refresh" title="Refresh">⟳</button>
        <button class="icon-btn" id="btn-security" title="Security / Lock">🔒</button>
      `;
    } else if (state.tab === 'machines') {
      actions = `
        <button class="icon-btn" id="btn-refresh">⟳ Refresh</button>
        <button class="icon-btn" id="btn-security">🔒</button>
      `;
    } else if (state.tab === 'files') {
      actions = `
        <button class="icon-btn" id="btn-files-up">↑ Up</button>
        <button class="icon-btn" id="btn-files-refresh">⟳</button>
      `;
    } else if (state.tab === 'board') {
      actions = `
        <button class="icon-btn accent" id="btn-board-post">+ Note</button>
        <button class="icon-btn" id="btn-board-refresh">⟳</button>
      `;
    }
    return `
      <header class="topbar">
        <div class="topbar-title">${titles[state.tab]}${host}</div>
        ${actions}
      </header>
    `;
  }

  function renderBottomNav() {
    const att = state.snapshot?.attention_count || 0;
    const appr = state.snapshot?.approvals_count || 0;
    const item = (id, icon, label, badge) => `
      <button class="nav-item ${state.tab === id ? 'active' : ''}" data-nav="${id}">
        <span class="nav-icon">${icon}</span>
        <span>${label}</span>
        ${badge > 0 ? `<span class="nav-badge">${badge}</span>` : ''}
      </button>
    `;
    return `
      <nav class="bottom-nav">
        ${item('agents', '✦', 'Agents', att)}
        ${item('machines', '⛭', 'Machines', 0)}
        ${item('files', '◫', 'Files', 0)}
        ${item('board', '▤', 'Board', appr)}
      </nav>
    `;
  }

  function renderAgentsView() {
    const snap = state.snapshot;
    if (!snap) return '<div class="empty-state">Loading fleet…</div>';
    const machines = snap.machines.filter((m) => m.enabled);
    const sessions = snap.sessions || [];
    const waiting = sessions.filter((s) => !s.dead && s.needs_attention);
    const query = state.agentSearch.trim().toLowerCase();

    let html = '';

    if (snap.approvals_count > 0) {
      html += `
        <button class="alert-banner" id="banner-approvals">
          <span>⚑</span>
          <span>${snap.approvals_count} cross-machine approval${snap.approvals_count > 1 ? 's' : ''} waiting<span class="sub">Tap to review & approve</span></span>
        </button>
      `;
    }

    if (waiting.length > 0) {
      const first = waiting[0];
      html += `
        <button class="alert-banner" data-open-session="${escapeHtml(first.target_id)}|${escapeHtml(first.id)}">
          <span>!</span>
          <span>${waiting.length} waiting for input: ${escapeHtml(first.label)}<span class="sub">${escapeHtml(first.attention_reason || 'Tap to jump to terminal')}</span></span>
        </button>
      `;
    }

    html += `
      <div class="search-row">
        <input class="input" id="agent-search" type="search" placeholder="Filter agents or folders…" value="${escapeHtml(state.agentSearch)}">
      </div>
    `;

    if (machines.length > 1) {
      html += `<div class="filter-strip">
        <button class="chip ${state.machineFilter === 'all' ? 'active' : ''}" data-mfilter="all">All (${sessions.filter((s) => !s.dead).length})</button>
        ${machines.map((m) => `
          <button class="chip ${state.machineFilter === m.id ? 'active' : ''}" data-mfilter="${escapeHtml(m.id)}">
            ${escapeHtml(m.label)} (${m.live_count})
          </button>
        `).join('')}
      </div>`;
    }

    const filtered = sessions.filter((s) => {
      if (state.machineFilter !== 'all' && s.target_id !== state.machineFilter) return false;
      if (query) {
        const hay = `${s.label} ${s.path} ${s.target_id} ${s.kind} ${s.profile || ''}`.toLowerCase();
        if (!hay.includes(query)) return false;
      }
      return true;
    });

    const live = filtered.filter((s) => !s.dead);
    const archived = filtered.filter((s) => s.dead);

    if (!live.length && !archived.length) {
      html += `<div class="empty-state">No sessions found.<br><button class="btn btn-primary" style="margin-top:12px" id="btn-empty-new">+ Launch Agent</button></div>`;
      return html;
    }

    // Group live sessions by (temporary ? Temporal Chat : target+path),
    // placing each root's entire descendant subtree beneath it.
    const groups = [];
    const groupMap = new Map();
    const liveIds = new Set(live.map((s) => s.id));
    const liveChildren = new Map();
    const liveRoots = [];
    for (const s of live) {
      if (s.parent && s.parent !== s.id && liveIds.has(s.parent)) {
        if (!liveChildren.has(s.parent)) liveChildren.set(s.parent, []);
        liveChildren.get(s.parent).push(s);
      } else {
        liveRoots.push(s);
      }
    }
    const liveSeen = new Set();
    const pushSubtree = (items, node, isChild) => {
      if (liveSeen.has(node.id)) return;
      liveSeen.add(node.id);
      items.push(isChild ? { ...node, _isChild: true } : node);
      for (const child of liveChildren.get(node.id) || []) {
        pushSubtree(items, child, true);
      }
    };
    const ensureGroup = (s) => {
      const key = s.temporary ? '__temporal__' : `${s.target_id}::${s.path}`;
      if (!groupMap.has(key)) {
        const g = {
          key,
          title: s.temporary ? 'Temporal Chat' : (machines.length > 1 ? `${s.target_id}  ${truncatePathTail(s.path, 34)}` : truncatePathTail(s.path, 40)),
          fullPath: s.path,
          target: s.target_id,
          temporary: s.temporary,
          items: [],
        };
        groupMap.set(key, g);
        groups.push(g);
      }
      return groupMap.get(key);
    };
    for (const root of liveRoots) {
      pushSubtree(ensureGroup(root).items, root, false);
    }
    // Cycle-safe fallback: any live session left unvisited still appears.
    for (const s of live) {
      if (!liveSeen.has(s.id)) {
        pushSubtree(ensureGroup(s).items, s, false);
      }
    }

    for (const g of groups) {
      const anyAtt = g.items.some((s) => s.needs_attention);
      const anyWork = g.items.some((s) => s.working);
      html += `
        <section class="folder-group">
          <div class="folder-head ${anyAtt ? 'attention' : anyWork ? 'working' : ''}">
            <span class="folder-path">${escapeHtml(g.title)}</span>
            ${!g.temporary ? `<button class="btn btn-ghost btn-sm" style="min-height:24px;padding:2px 6px;font-size:12px" data-launch-dir="${escapeHtml(g.target)}|${escapeHtml(g.fullPath)}">+ Here</button>` : ''}
          </div>
          ${g.items.map((s) => renderAgentRow(s)).join('')}
        </section>
      `;
    }

    if (archived.length > 0) {
      const archivedRows = state.showArchived ? buildSessionTreeRows(archived) : [];
      html += `
        <section class="folder-group">
          <button class="folder-head" id="btn-toggle-archived" style="width:100%;cursor:pointer">
            <span>${state.showArchived ? '▾' : '▸'} Archived (${archived.length})</span>
            <span>${state.showArchived ? 'Hide' : 'Show'}</span>
          </button>
          ${state.showArchived ? archivedRows.map((s) => renderAgentRow(s)).join('') : ''}
        </section>
      `;
    }

    return html;
  }

  function renderAgentRow(s) {
    const v = runtimeVisual(s.kind);
    const statusClass = s.needs_attention ? 'attention' : s.working ? 'working' : '';
    const statusLabel = s.dead
      ? 'archived'
      : s.needs_attention
      ? 'waiting'
      : s.working
      ? 'working'
      : 'idle';
    return `
      <div class="agent-row ${statusClass} ${s._isChild ? 'subagent' : ''}">
        <button style="display:flex;align-items:center;gap:10px;flex:1;min-width:0;text-align:left"
          data-open-session="${escapeHtml(s.target_id)}|${escapeHtml(s.id)}">
          <span class="agent-glyph" style="color:${v.color}">
            ${v.glyph}
            ${!s.dead ? `<span class="status-dot ${statusClass}"></span>` : ''}
          </span>
          <span class="agent-main">
            <div class="agent-name">${escapeHtml(s.label)}</div>
            <div class="agent-meta">
              <span class="tag ${statusClass}">${statusLabel}</span>
              <span>${v.name}</span>
              ${s.kind === 'agy' && (s.profile || s.profile_auto) ? `<span class="tag profile">${s.profile_auto ? '⚡ ' : ''}${escapeHtml(s.profile || 'default')}</span>` : ''}
              ${s.used_at ? `<span>${formatTimeAgo(s.used_at * 1000)}</span>` : ''}
            </div>
          </span>
        </button>
        <button class="row-more" data-agent-menu="${escapeHtml(s.target_id)}|${escapeHtml(s.id)}" aria-label="Actions">⋯</button>
      </div>
    `;
  }

  function renderTerminalWorkspace() {
    const s = state.activeSession;
    const v = runtimeVisual(s.kind);
    return `
      <div class="term-workspace">
        <header class="topbar">
          <button class="icon-btn accent" id="term-back" title="Back to Agents">←</button>
          <div class="topbar-title" style="display:flex;align-items:center;gap:6px">
            <span style="color:${v.color}">${v.glyph}</span>
            <span style="overflow:hidden;text-overflow:ellipsis">${escapeHtml(s.label)}</span>
            <span id="term-conn-badge" class="tag">${state.wsStatus}</span>
          </div>
          ${s.kind === 'agy' && !s.dead && !s.parent ? `<button class="icon-btn" id="term-profiles" title="Agy Profiles">👤</button>` : ''}
          <button class="icon-btn" id="term-files" title="Browse folder">◫</button>
          <button class="icon-btn" id="term-font-dn" title="Smaller font">A-</button>
          <button class="icon-btn" id="term-font-up" title="Larger font">A+</button>
          <button class="icon-btn" id="term-refresh" title="Refresh screen">⟳</button>
        </header>

        <div class="term-viewport-wrap">
          <div class="term-screen" id="term-screen" tabindex="0"></div>
        </div>

        ${s.dead ? (() => {
          const sub = archivedSubagentCount(s.target_id, s.id);
          const extra = sub > 0 ? ` (+${sub} subagent${sub === 1 ? '' : 's'})` : '';
          return `
          <div class="term-dock" style="padding:10px 12px;display:flex;gap:8px;justify-content:center">
            <button class="btn btn-primary" id="term-resume-archived">Resume Archived Session${extra}</button>
            <button class="btn" id="term-back-bottom">Back to Agents</button>
          </div>
        `;
        })() : `
          <div class="term-dock">
            <div class="key-strip">
              <button class="kbtn esc" data-tkey="Escape">Esc</button>
              <button class="kbtn" data-tkey="Tab">Tab</button>
              <button class="kbtn" data-tkey="BackTab">S-Tab</button>
              <button class="kbtn danger" data-tkey="CtrlC">^C</button>
              <button class="kbtn" data-tkey="CtrlD">^D</button>
              <button class="kbtn" data-tkey="ArrowLeft">←</button>
              <button class="kbtn" data-tkey="ArrowUp">↑</button>
              <button class="kbtn" data-tkey="ArrowDown">↓</button>
              <button class="kbtn" data-tkey="ArrowRight">→</button>
              <button class="kbtn" id="term-scroll-up">Pg↑</button>
              <button class="kbtn" id="term-scroll-dn">Pg↓</button>
              <button class="kbtn" id="term-paste">Paste</button>
              <button class="kbtn ${state.termMode === 'direct' ? 'active' : ''}" id="term-toggle-mode">
                ${state.termMode === 'direct' ? 'Direct ●' : 'Direct'}
              </button>
            </div>
            ${state.termMode === 'compose' ? `
              <div class="composer">
                <textarea id="term-composer-input" rows="1" placeholder="Message (IME / 中文)…"></textarea>
                <button class="send-btn sub" id="term-send-raw" title="Send text without Enter">↳</button>
                <button class="send-btn" id="term-send-enter">Send ⏎</button>
              </div>
            ` : `
              <div class="composer">
                <input id="term-direct-input" class="input" style="padding:8px 11px" placeholder="Direct keystrokes active — tap here to type live…" autocomplete="off" autocorrect="off" autocapitalize="off" spellcheck="false">
                <button class="send-btn" data-tkey="Enter">⏎</button>
              </div>
            `}
          </div>
        `}
      </div>
    `;
  }

  function renderMachinesView() {
    const machines = state.snapshot?.machines || [];
    if (!machines.length) return '<div class="empty-state">No machines discovered.</div>';
    return machines.map((m) => {
      const stateTag = m.state === 'online' ? 'working' : m.state === 'offline' ? 'attention' : '';
      return `
        <div class="card">
          <div class="machine-head">
            <div style="min-width:0">
              <div style="font-weight:700;font-size:15px">${escapeHtml(m.label)}</div>
              <div class="agent-meta" style="margin-top:4px">
                <span class="tag ${stateTag}">${escapeHtml(m.state)}</span>
                ${m.enabled ? `<span>${m.live_count} running</span>` : ''}
                ${m.working_count ? `<span class="tag working">${m.working_count} working</span>` : ''}
                ${m.attention_count ? `<span class="tag attention">${m.attention_count} waiting</span>` : ''}
              </div>
            </div>
            <button class="switch ${m.enabled ? 'on' : ''}" data-toggle-machine="${escapeHtml(m.id)}" aria-label="Toggle ${escapeHtml(m.label)}"></button>
          </div>
          ${m.error ? `<div class="error-box">${escapeHtml(m.error)}</div>` : ''}
          ${m.enabled ? `
            <div class="row-actions">
              <button class="btn btn-sm" data-machine-agents="${escapeHtml(m.id)}">Agents</button>
              <button class="btn btn-sm" data-machine-files="${escapeHtml(m.id)}">Files</button>
              <button class="btn btn-sm" data-machine-profiles="${escapeHtml(m.id)}">Profiles</button>
              <button class="btn btn-sm btn-primary" data-machine-launch="${escapeHtml(m.id)}">+ Launch</button>
            </div>
          ` : ''}
        </div>
      `;
    }).join('');
  }

  function renderFilesView() {
    const machines = enabledMachines();
    if (!machines.length) return '<div class="empty-state">Enable a machine to browse files.</div>';
    let html = `
      <div class="filter-strip">
        ${machines.map((m) => `
          <button class="chip ${state.filesTarget === m.id ? 'active' : ''}" data-ftarget="${escapeHtml(m.id)}">
            ${escapeHtml(m.label)}
          </button>
        `).join('')}
      </div>
    `;

    if (state.filePreview) {
      const p = state.filePreview;
      html += `
        <div class="card">
          <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;margin-bottom:10px">
            <button class="btn btn-sm" id="btn-preview-close">← Back</button>
            <div class="folder-path" style="flex:1">${escapeHtml(truncatePathTail(p.path, 32))}</div>
            <button class="btn btn-sm btn-primary" id="btn-preview-dl">Download</button>
          </div>
          <div class="agent-meta" style="margin-bottom:10px">
            <span class="tag">${escapeHtml(p.kind)}</span>
            <span>${formatBytes(p.size)}</span>
            ${p.truncated ? '<span class="tag attention">truncated</span>' : ''}
          </div>
          ${p.image_data_url
            ? `<img class="img-preview" src="${p.image_data_url}" alt="${escapeHtml(p.path)}">`
            : `<pre class="code-preview">${escapeHtml(p.content || '(Empty or binary file)')}</pre>`}
        </div>
      `;
      return html;
    }

    html += `
      <div class="card" style="padding:10px 12px">
        <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;margin-bottom:8px">
          <div class="folder-path" style="flex:1;color:var(--accent)">${escapeHtml(truncatePathTail(state.filesPath || '~', 38))}</div>
          <button class="btn btn-sm btn-primary" id="btn-files-launch-here">+ Agent Here</button>
        </div>
        <form id="files-search-form" class="search-row" style="margin-bottom:0">
          <input id="files-search-input" class="input" type="search" placeholder="Search filenames (e.g. *.rs)…" value="${escapeHtml(state.filesQuery)}">
          <button type="submit" class="btn btn-sm">Find</button>
        </form>
      </div>
    `;

    if (state.filesError) html += `<div class="error-box">${escapeHtml(state.filesError)}</div>`;
    if (state.filesLoading) return html + '<div class="empty-state">Loading files…</div>';

    if (!state.filesEntries.length) {
      return html + '<div class="empty-state">Empty directory</div>';
    }

    html += `<div class="folder-group">
      ${state.filesEntries.map((e) => {
        const icon = e.kind === 'dir' ? '▸' : e.symlink ? '↗' : '·';
        const color = e.kind === 'dir' ? 'var(--accent)' : e.symlink ? 'var(--codex)' : 'var(--text)';
        return `
          <button class="file-row" data-file-open="${escapeHtml(e.kind)}|${escapeHtml(e.path)}">
            <span style="color:${color};font-weight:700;width:14px">${icon}</span>
            <span class="file-name" style="color:${color}">${escapeHtml(e.name)}</span>
            <span class="file-size">${e.kind === 'file' ? formatBytes(e.size) : ''}</span>
          </button>
        `;
      }).join('')}
    </div>`;
    return html;
  }

  function renderBoardView() {
    const apprCount = state.approvals.length;
    let html = `
      <div class="filter-strip">
        <button class="chip ${state.boardTab === 'notes' ? 'active' : ''}" data-btab="notes">Talk Board</button>
        <button class="chip ${state.boardTab === 'approvals' ? 'active' : ''}" data-btab="approvals">
          Approvals ${apprCount > 0 ? `(${apprCount})` : ''}
        </button>
      </div>
    `;

    if (state.boardTab === 'approvals') {
      if (!state.approvals.length) {
        return html + '<div class="empty-state">No pending cross-machine approvals.</div>';
      }
      return html + state.approvals.map((a) => `
        <div class="card">
          <div style="display:flex;justify-content:space-between;align-items:center;gap:8px">
            <span class="tag attention">${escapeHtml(a.tool)}</span>
            <span style="font-size:12px;color:var(--muted)">${formatTimeAgo(a.at_ms)}</span>
          </div>
          <div style="font-weight:700;margin-top:8px">${escapeHtml(a.ask || a.tool)}</div>
          <div class="agent-meta" style="margin-top:4px">
            <span>From: ${escapeHtml(a.asker || a.session)} (${escapeHtml(a.origin || 'local')})</span>
            <span>→ ${escapeHtml(a.machine)}</span>
          </div>
          ${a.detail ? `<pre class="code-preview" style="margin-top:8px;max-height:140px">${escapeHtml(a.detail)}</pre>` : ''}
          <div class="row-actions">
            <button class="btn btn-success btn-sm" data-approve="${escapeHtml(a.id)}|once">Allow Once</button>
            <button class="btn btn-primary btn-sm" data-approve="${escapeHtml(a.id)}|always">Always</button>
            <button class="btn btn-danger btn-sm" data-approve="${escapeHtml(a.id)}|deny">Deny</button>
          </div>
        </div>
      `).join('');
    }

    html += `
      <div class="filter-strip">
        ${['all', 'global', 'machine', 'path', 'task'].map((sc) => `
          <button class="chip ${state.boardScope === sc ? 'active' : ''}" data-bscope="${sc}">
            ${sc === 'path' ? 'Folder' : sc === 'task' ? 'Thread' : sc[0].toUpperCase() + sc.slice(1)}
          </button>
        `).join('')}
      </div>
    `;
    if (state.boardLoading) return html + '<div class="empty-state">Loading board…</div>';
    if (!state.boardMessages.length) return html + '<div class="empty-state">No notes on the talk board yet.</div>';
    return html + state.boardMessages.map((m) => `
      <div class="board-note">
        <div class="board-note-head">
          <span><strong>${escapeHtml(m.author)}</strong>${m.author_machine ? `@${escapeHtml(m.author_machine)}` : ''} · <span class="tag">${escapeHtml(m.scope)}</span></span>
          <span>${formatTimeAgo(m.ts_ms)}</span>
        </div>
        <div class="board-note-body">${escapeHtml(m.text)}</div>
      </div>
    `).join('');
  }

  function renderModalHtml() {
    const m = state.modal;
    if (!m) return '';
    let content = '';
    if (m.type === 'agent_menu') {
      const s = m.session;
      content = `
        <div class="modal-head">
          <div class="modal-title">${escapeHtml(s.label)}</div>
          <button class="icon-btn" data-close-modal>✕</button>
        </div>
        <div class="folder-path" style="color:var(--muted);margin-bottom:14px">${escapeHtml(s.target_id)}:${escapeHtml(s.path)}</div>
        <div style="display:flex;flex-direction:column;gap:8px">
          <button class="btn btn-primary" id="menu-open">Open Terminal</button>
          ${s.dead && s.kind !== 'terminal' && !s.temporary ? (() => {
            const sub = archivedSubagentCount(s.target_id, s.id);
            const extra = sub > 0 ? ` (+${sub} subagent${sub === 1 ? '' : 's'})` : '';
            return `<button class="btn btn-primary" id="menu-resume">Resume Session${extra}</button>`;
          })() : ''}
          ${!s.dead ? (() => {
            const sub = archivedSubagentCount(s.target_id, s.id);
            return sub > 0 ? `<button class="btn" id="menu-resume-subagents">Resume ${sub} Archived Subagent${sub === 1 ? '' : 's'}</button>` : '';
          })() : ''}
          <button class="btn" id="menu-rename">Rename</button>
          ${s.kind === 'agy' && !s.dead && !s.parent ? (() => {
            const sub = liveAgySubagentCount(s.target_id, s.id);
            const extra = sub > 0 ? ` (+${sub} subagent${sub === 1 ? '' : 's'})` : '';
            return `<button class="btn" id="menu-profiles">Switch Agy Profile${extra}</button>`;
          })() : ''}
          ${s.kind === 'agy' && !s.dead && s.parent ? `<div style="font-size:12px;color:var(--muted);padding:4px 2px">Profile follows main agent (switch the main agent to move this subagent).</div>` : ''}
          <button class="btn" id="menu-files">Browse Folder</button>
          <button class="btn btn-danger" id="menu-archive">${s.kind === 'terminal' || s.temporary || s.dead ? 'Remove Permanently' : 'Archive Session'}</button>
        </div>
      `;
    } else if (m.type === 'rename') {
      content = `
        <div class="modal-head">
          <div class="modal-title">Rename Session</div>
          <button class="icon-btn" data-close-modal>✕</button>
        </div>
        <form id="rename-form">
          <label class="field-label">Display Name (blank restores folder name)</label>
          <input id="rename-input" class="input" value="${escapeHtml(m.value)}" autofocus>
          <div class="row-actions">
            <button type="submit" class="btn btn-primary" style="flex:1">Save</button>
            <button type="button" class="btn" data-close-modal>Cancel</button>
          </div>
        </form>
      `;
    } else if (m.type === 'launch') {
      const machines = enabledMachines();
      const targetObj = machines.find((x) => x.id === m.target) || machines[0];
      const kinds = m.temporary
        ? (targetObj?.runtimes || ['codex', 'claude', 'agy']).filter((k) => k !== 'terminal')
        : (targetObj?.runtimes?.length ? targetObj.runtimes : ['codex', 'claude', 'agy', 'terminal']);
      content = `
        <div class="modal-head">
          <div class="modal-title">${m.temporary ? 'New Temporal Chat' : 'Launch Agent'}</div>
          <button class="icon-btn" data-close-modal>✕</button>
        </div>
        ${machines.length > 1 ? `
          <label class="field-label">Machine</label>
          <select id="launch-target" class="select">
            ${machines.map((x) => `<option value="${escapeHtml(x.id)}" ${x.id === m.target ? 'selected' : ''}>${escapeHtml(x.label)}</option>`).join('')}
          </select>
        ` : ''}
        <label class="field-label">Runtime</label>
        <div class="pill-grid">
          ${kinds.map((k) => {
            const v = runtimeVisual(k);
            return `<button type="button" class="runtime-pill ${m.kind === k ? 'active' : ''}" data-lkind="${k}">${v.glyph} ${v.name}</button>`;
          }).join('')}
        </div>
        ${m.kind === 'agy' && m.profiles.length > 0 ? `
          <label class="field-label">Agy Profile</label>
          <select id="launch-profile" class="select">
            ${m.canLoadBalance ? `<option value="auto" ${m.profile === 'auto' ? 'selected' : ''}>${escapeHtml(autoLbOptionLabel(m.recommended))}</option>` : ''}
            ${m.profiles.map((p) => {
              const u = p.signed_in ? formatProfileUsage(p.usage) : null;
              const detail = !p.signed_in ? ' (not signed in)' : u ? ` (${u.text})` : '';
              return `<option value="${escapeHtml(p.name)}" ${m.profile === p.name ? 'selected' : ''}>${escapeHtml(p.name)}${p.active ? ' · active' : ''}${escapeHtml(detail)}</option>`;
            }).join('')}
          </select>
        ` : ''}
        ${!m.temporary ? `
          <div style="display:flex;justify-content:space-between;align-items:center;margin-top:12px">
            <label class="field-label" style="margin:0">Working Directory</label>
            <button type="button" class="btn btn-sm" id="launch-browse">Browse</button>
          </div>
          <input id="launch-path" class="input" style="margin-top:6px" value="${escapeHtml(m.path)}" placeholder="/path/to/project">
          ${m.browsingDirs ? `
            <div class="folder-group" style="margin-top:8px;max-height:170px;overflow-y:auto">
              <button type="button" class="file-row" data-bdir="__up__"><span>↑</span><span class="file-name">.. (parent)</span></button>
              ${m.browsingDirs.map((d) => `<button type="button" class="file-row" data-bdir="${escapeHtml(d)}"><span style="color:var(--accent)">▸</span><span class="file-name">${escapeHtml(d)}</span></button>`).join('')}
            </div>
          ` : ''}
        ` : ''}
        <label class="field-label">Label (optional)</label>
        <input id="launch-label" class="input" value="${escapeHtml(m.label)}" placeholder="${m.temporary ? 'Temporal Chat' : 'Optional session name'}">
        ${!m.temporary && m.kind !== 'terminal' ? `
          <div style="display:flex;justify-content:space-between;align-items:center;margin-top:12px">
            <label class="field-label" style="margin:0">Conversation</label>
            <button type="button" class="btn btn-sm" id="launch-scan-resumes">Scan History</button>
          </div>
          ${m.resumes ? `
            <select id="launch-resume-sel" class="select" style="margin-top:6px">
              <option value="">Start a new conversation</option>
              ${m.resumes.map((r) => `<option value="${escapeHtml(r.id)}" ${m.selectedResume === r.id ? 'selected' : ''}>Resume: ${escapeHtml(r.summary || r.id)} (${escapeHtml(r.updated_at)})</option>`).join('')}
            </select>
          ` : ''}
        ` : ''}
        ${m.error ? `<div class="error-box">${escapeHtml(m.error)}</div>` : ''}
        <button class="btn btn-primary btn-block" id="launch-submit" ${m.busy ? 'disabled' : ''}>
          ${m.busy ? 'Starting…' : m.selectedResume ? 'Resume Session' : 'Launch'}
        </button>
      `;
    } else if (m.type === 'profiles') {
      content = `
        <div class="modal-head">
          <div class="modal-title">Agy Profiles (${escapeHtml(m.target)})${m.refreshing ? ' <span style="font-size:12px;color:var(--muted)">· refreshing…</span>' : ''}</div>
          <div style="display:flex;gap:6px;align-items:center">
            <button class="icon-btn" id="prof-refresh-btn" title="Refresh quota">${m.refreshing ? '…' : '↻'}</button>
            <button class="icon-btn" data-close-modal>✕</button>
          </div>
        </div>
        ${m.session ? `<p style="font-size:13px;color:var(--muted);margin:0 0 10px">Move <strong>${escapeHtml(m.session.label)}</strong>${m.subagentCount > 0 ? ` (+${m.subagentCount} subagent${m.subagentCount === 1 ? '' : 's'})` : ''} to another profile (${m.subagentCount > 0 ? 'all conversations move together' : 'its conversation travels with it'}).</p>` : ''}
        ${m.loading ? '<div class="empty-state">Loading profiles & quota…</div>' : `
          <div class="folder-group">
            ${m.canLoadBalance ? `
              <div class="agent-row">
                <div class="agent-main">
                  <div class="agent-name">⚡ auto (load balance)</div>
                  <div class="agent-meta">
                    ${(m.session ? m.session.profile_auto : m.autoActive) ? '<span class="tag working">active</span>' : ''}
                    ${m.recommended ? `<span class="tag profile">→ ${escapeHtml(m.recommended.name)}${m.recommended.summary ? ' · ' + escapeHtml(m.recommended.summary) : ''}</span>` : ''}
                  </div>
                </div>
                ${m.session
                  ? `<button class="btn btn-sm ${m.session.profile_auto ? '' : 'btn-primary'}" data-prof-switch="auto">${m.session.profile_auto ? 'Auto On' : 'Use Auto'}</button>`
                  : `<button class="btn btn-sm ${m.autoActive ? '' : 'btn-primary'}" data-prof-act="auto">${m.autoActive ? 'Active' : 'Use Auto'}</button>`}
              </div>
            ` : ''}
            ${m.profiles.map((p) => {
              const u = p.signed_in ? formatProfileUsage(p.usage, true) : null;
              return `
              <div class="agent-row">
                <div class="agent-main">
                  <div class="agent-name">${escapeHtml(p.name)}</div>
                  <div class="agent-meta">
                    ${p.active ? '<span class="tag working">active</span>' : ''}
                    ${p.signed_in ? '<span class="tag profile">signed in</span>' : '<span class="tag">not signed in</span>'}
                    ${u ? `<span class="tag ${u.cls}">${escapeHtml(u.text)}</span>` : ''}
                  </div>
                </div>
                ${m.session
                  ? `<button class="btn btn-sm btn-primary" data-prof-switch="${escapeHtml(p.name)}">Move Here</button>`
                  : `<button class="btn btn-sm ${p.active ? '' : 'btn-primary'}" data-prof-act="${escapeHtml(p.name)}">${p.active ? 'Active' : 'Use'}</button>`}
                ${p.name !== 'default' ? `<button class="btn btn-sm" data-prof-ren="${escapeHtml(p.name)}">Rename</button>` : ''}
                ${p.name !== 'default' ? `<button class="btn btn-sm btn-danger" data-prof-del="${escapeHtml(p.name)}">Del</button>` : ''}
              </div>
              ${m.renamingFrom === p.name ? `
              <form class="search-row" data-prof-ren-form="${escapeHtml(p.name)}" style="padding:4px 8px 10px">
                <input class="input" data-prof-ren-input="${escapeHtml(p.name)}" value="${escapeHtml(m.renameDraft ?? p.name)}" placeholder="New profile name…">
                <button type="submit" class="btn btn-primary btn-sm">Save</button>
                <button type="button" class="btn btn-sm" data-prof-ren-cancel>Cancel</button>
              </form>
              ` : ''}
            `;
            }).join('')}
          </div>
          <p style="font-size:12px;color:var(--muted);margin:8px 2px 0">
            Main Agy agents in <strong>auto</strong> mode automatically spawn <strong>auto</strong> load-balanced subagents; pinned main agents pass their concrete profile to subagents.
          </p>
          <form id="prof-create-form" class="search-row" style="margin-top:10px">
            <input id="prof-new-name" class="input" placeholder="New profile name…" value="${escapeHtml(m.newName)}">
            <button type="submit" class="btn btn-primary btn-sm">+ Add</button>
          </form>
        `}
        ${m.error ? `<div class="error-box">${escapeHtml(m.error)}</div>` : ''}
      `;
    } else if (m.type === 'board_post') {
      content = `
        <div class="modal-head">
          <div class="modal-title">Post Board Note</div>
          <button class="icon-btn" data-close-modal>✕</button>
        </div>
        <form id="board-post-form">
          <label class="field-label">Scope</label>
          <select id="board-post-scope" class="select">
            <option value="global">Global (all machines)</option>
            <option value="machine">This machine</option>
          </select>
          <label class="field-label">Note</label>
          <textarea id="board-post-text" class="textarea" rows="4" placeholder="Record a durable finding or decision…"></textarea>
          <button type="submit" class="btn btn-primary btn-block">Post Note</button>
        </form>
      `;
    } else if (m.type === 'security') {
      const shareUrl = `${location.origin}/#k=${C.b64urlEncode(client.masterKey)}`;
      content = `
        <div class="modal-head">
          <div class="modal-title">Encrypted Session</div>
          <button class="icon-btn" data-close-modal>✕</button>
        </div>
        <div class="e2e-pill">🔒 ChaCha20-Poly1305 AEAD + HKDF-SHA256</div>
        <p style="font-size:13px;color:var(--muted);margin:0 0 10px">
          Every API call and terminal frame is encrypted with per-session directional keys and strictly monotonic sequence counters.
        </p>
        <label class="field-label">Quick-connect link (key stays in #fragment)</label>
        <input class="input" readonly value="${escapeHtml(shareUrl)}" id="share-url-input">
        <div class="row-actions">
          <button class="btn btn-primary" id="btn-copy-share" style="flex:1">Copy Link</button>
          <button class="btn btn-danger" id="btn-logout">Lock & Sign Out</button>
        </div>
      `;
    }
    return `<div class="modal-backdrop" id="modal-backdrop"><div class="modal-sheet">${content}</div></div>`;
  }

  // -------------------------------------------------------------------------
  // Event Binding
  // -------------------------------------------------------------------------
  function bindLockEvents() {
    const form = document.getElementById('unlock-form');
    if (form) {
      form.onsubmit = (e) => {
        e.preventDefault();
        const secret = document.getElementById('unlock-secret').value;
        const remember = document.getElementById('unlock-remember').checked;
        submitUnlock(secret, remember);
      };
    }
  }

  function bindMainEvents() {
    document.querySelectorAll('[data-nav]').forEach((btn) => {
      btn.onclick = () => {
        state.tab = btn.dataset.nav;
        if (state.tab === 'files' && !state.filesPath) loadFiles(state.filesTarget, '');
        if (state.tab === 'board') loadBoard();
        render();
      };
    });

    const onClick = (id, fn) => { const el = document.getElementById(id); if (el) el.onclick = fn; };
    onClick('btn-new-agent', () => openLaunchModal({ temporary: false }));
    onClick('btn-empty-new', () => openLaunchModal({ temporary: false }));
    onClick('btn-new-tmp', () => openLaunchModal({ temporary: true }));
    onClick('btn-refresh', async () => {
      showToast('Refreshing fleet…');
      try {
        state.snapshot = await client.rpc('refresh');
        render();
        showToast('Fleet refreshed');
      } catch (err) {
        showToast(err.message);
      }
    });
    onClick('btn-security', () => { state.modal = { type: 'security' }; render(); });
    onClick('banner-approvals', () => { state.tab = 'board'; state.boardTab = 'approvals'; loadBoard(); });
    onClick('btn-toggle-archived', () => { state.showArchived = !state.showArchived; render(); });

    const searchEl = document.getElementById('agent-search');
    if (searchEl) {
      searchEl.oninput = (e) => {
        state.agentSearch = e.target.value;
        const pos = e.target.selectionStart;
        render();
        const next = document.getElementById('agent-search');
        if (next) { next.focus(); next.setSelectionRange(pos, pos); }
      };
    }

    document.querySelectorAll('[data-mfilter]').forEach((b) => {
      b.onclick = () => { state.machineFilter = b.dataset.mfilter; render(); };
    });

    document.querySelectorAll('[data-open-session]').forEach((b) => {
      b.onclick = () => {
        const [tid, sid] = b.dataset.openSession.split('|');
        const s = state.snapshot?.sessions?.find((x) => x.target_id === tid && x.id === sid);
        if (s) openSession(s);
      };
    });

    document.querySelectorAll('[data-agent-menu]').forEach((b) => {
      b.onclick = (e) => {
        e.stopPropagation();
        const [tid, sid] = b.dataset.agentMenu.split('|');
        const s = state.snapshot?.sessions?.find((x) => x.target_id === tid && x.id === sid);
        if (s) { state.modal = { type: 'agent_menu', session: s }; render(); }
      };
    });

    document.querySelectorAll('[data-launch-dir]').forEach((b) => {
      b.onclick = () => {
        const [target, path] = b.dataset.launchDir.split('|');
        openLaunchModal({ target, path });
      };
    });

    // Machines tab
    document.querySelectorAll('[data-toggle-machine]').forEach((b) => {
      b.onclick = async () => {
        const target = b.dataset.toggleMachine;
        try {
          state.snapshot = await client.rpc('machine.toggle', { target });
          render();
        } catch (err) { showToast(err.message); }
      };
    });
    document.querySelectorAll('[data-machine-agents]').forEach((b) => {
      b.onclick = () => { state.machineFilter = b.dataset.machineAgents; state.tab = 'agents'; render(); };
    });
    document.querySelectorAll('[data-machine-files]').forEach((b) => {
      b.onclick = () => { state.tab = 'files'; loadFiles(b.dataset.machineFiles, ''); };
    });
    document.querySelectorAll('[data-machine-profiles]').forEach((b) => {
      b.onclick = () => openProfilesModal(b.dataset.machineProfiles, null);
    });
    document.querySelectorAll('[data-machine-launch]').forEach((b) => {
      b.onclick = () => openLaunchModal({ target: b.dataset.machineLaunch });
    });

    // Files tab
    document.querySelectorAll('[data-ftarget]').forEach((b) => {
      b.onclick = () => loadFiles(b.dataset.ftarget, '');
    });
    onClick('btn-files-up', () => loadFiles(state.filesTarget, parentPath(state.filesPath)));
    onClick('btn-files-refresh', () => loadFiles(state.filesTarget, state.filesPath));
    onClick('btn-files-launch-here', () => openLaunchModal({ target: state.filesTarget, path: state.filesPath }));
    onClick('btn-preview-close', () => { state.filePreview = null; render(); });
    onClick('btn-preview-dl', () => state.filePreview && downloadFile(state.filePreview.path));
    const fForm = document.getElementById('files-search-form');
    if (fForm) {
      fForm.onsubmit = (e) => {
        e.preventDefault();
        state.filesQuery = document.getElementById('files-search-input').value;
        searchFiles(state.filesQuery);
      };
    }
    document.querySelectorAll('[data-file-open]').forEach((b) => {
      b.onclick = () => {
        const [kind, ...rest] = b.dataset.fileOpen.split('|');
        const path = rest.join('|');
        if (kind === 'dir') {
          state.filesQuery = '';
          loadFiles(state.filesTarget, path);
        } else {
          previewFile(path);
        }
      };
    });

    // Board & Approvals tab
    document.querySelectorAll('[data-btab]').forEach((b) => {
      b.onclick = () => { state.boardTab = b.dataset.btab; loadBoard(); };
    });
    document.querySelectorAll('[data-bscope]').forEach((b) => {
      b.onclick = () => { state.boardScope = b.dataset.bscope; loadBoard(); };
    });
    onClick('btn-board-refresh', () => loadBoard());
    onClick('btn-board-post', () => { state.modal = { type: 'board_post' }; render(); });
    document.querySelectorAll('[data-approve]').forEach((b) => {
      b.onclick = async () => {
        const [id, verdict] = b.dataset.approve.split('|');
        try {
          await client.rpc('approvals.decide', { id, verdict });
          showToast(`Approval ${verdict}`);
          loadBoard();
          refreshSnapshot(true);
        } catch (err) { showToast(err.message); }
      };
    });
  }

  function bindTerminalEvents() {
    const onClick = (id, fn) => { const el = document.getElementById(id); if (el) el.onclick = fn; };
    const goBack = () => {
      closeTerminalWs();
      state.activeSession = null;
      render();
      refreshSnapshot(true);
    };
    onClick('term-back', goBack);
    onClick('term-back-bottom', goBack);
    onClick('term-refresh', () => {
      if (state.ws) state.ws.send({ type: 'refresh' });
      resizeActiveTerminal();
    });
    onClick('term-font-dn', () => {
      state.termFontSize = Math.max(9, state.termFontSize - 1);
      renderTerminalScreen();
      resizeActiveTerminal();
    });
    onClick('term-font-up', () => {
      state.termFontSize = Math.min(20, state.termFontSize + 1);
      renderTerminalScreen();
      resizeActiveTerminal();
    });
    onClick('term-files', () => {
      const s = state.activeSession;
      closeTerminalWs();
      state.activeSession = null;
      state.tab = 'files';
      loadFiles(s.target_id, s.path);
    });
    onClick('term-profiles', () => {
      const s = state.activeSession;
      openProfilesModal(s.target_id, s);
    });
    onClick('term-resume-archived', async () => {
      const s = state.activeSession;
      try {
        showToast('Resuming session…');
        const res = await client.rpc('agent.launch', {
          target: s.target_id,
          kind: s.kind,
          path: s.path,
          label: s.raw_label || '',
          resume_id: s.thread || undefined,
          revive: s.id,
          profile: s.parent ? undefined : (s.profile_auto ? 'auto' : (s.profile || undefined)),
        });
        await refreshSnapshot(true);
        const msg = formatResumeSubagentToast(res, '');
        if (msg) showToast(msg);
        const revived = state.snapshot?.sessions?.find((x) => x.id === res.session_id) || { ...s, id: res.session_id, dead: false };
        openSession(revived);
      } catch (err) { showToast(err.message); }
    });

    document.querySelectorAll('[data-tkey]').forEach((b) => {
      b.onclick = () => sendTermKey(b.dataset.tkey);
    });

    onClick('term-scroll-up', (e) => {
      if (!state.ws) return;
      const forceHistory = !!(e && e.altKey);
      if (!forceHistory && activeHistoryOffset() === 0 && state.termHistoryText === null && termOwnsLivePaging()) {
        sendTermKey('PageUp');
        return;
      }
      const step = Math.max(8, Math.floor((state.sentTermRows || state.termRows.length || 24) * 0.75));
      scrollTerminalHistoryBy(step);
    });
    onClick('term-scroll-dn', (e) => {
      if (!state.ws) return;
      const forceHistory = !!(e && e.altKey);
      if (activeHistoryOffset() === 0 && state.termHistoryText !== null) {
        jumpTerminalToLive();
        return;
      }
      if (!forceHistory && activeHistoryOffset() === 0 && termOwnsLivePaging()) {
        sendTermKey('PageDown');
        return;
      }
      const step = Math.max(8, Math.floor((state.sentTermRows || state.termRows.length || 24) * 0.75));
      scrollTerminalHistoryBy(-step);
    });
    onClick('term-paste', async () => {
      try {
        if (navigator.clipboard && navigator.clipboard.readText) {
          const text = await navigator.clipboard.readText();
          if (text && state.ws) {
            state.ws.send({ type: 'paste', text });
            showToast('Pasted');
            return;
          }
        }
      } catch (_) {}
      const ta = document.getElementById('term-composer-input') || document.getElementById('term-direct-input');
      if (ta) { ta.focus(); showToast('Long-press input box to paste'); }
    });
    onClick('term-toggle-mode', () => {
      state.termMode = state.termMode === 'compose' ? 'direct' : 'compose';
      render();
      const el = document.getElementById(state.termMode === 'direct' ? 'term-direct-input' : 'term-composer-input');
      if (el) el.focus();
    });

    const ta = document.getElementById('term-composer-input');
    if (ta) {
      ta.oninput = () => {
        ta.style.height = '38px';
        ta.style.height = Math.min(108, ta.scrollHeight) + 'px';
      };
      ta.onkeydown = (e) => {
        if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
          e.preventDefault();
          sendComposer(true);
        }
      };
    }
    onClick('term-send-enter', () => sendComposer(true));
    onClick('term-send-raw', () => sendComposer(false));

    const direct = document.getElementById('term-direct-input');
    if (direct) {
      direct.onkeydown = (e) => {
        if (e.isComposing) return;
        const map = {
          Escape: 'Escape', Tab: e.shiftKey ? 'BackTab' : 'Tab', Enter: 'Enter',
          Backspace: 'Backspace', Delete: 'Delete',
          ArrowUp: 'ArrowUp', ArrowDown: 'ArrowDown', ArrowLeft: 'ArrowLeft', ArrowRight: 'ArrowRight',
          PageUp: 'PageUp', PageDown: 'PageDown', Home: 'Home', End: 'End',
        };
        if (e.ctrlKey && e.key.length === 1) {
          const code = e.key.toLowerCase().charCodeAt(0) - 96;
          if (code >= 1 && code <= 26) {
            e.preventDefault();
            flushDirectInput();
            state.ws && state.ws.send({ type: 'input', data: String.fromCharCode(code) });
            return;
          }
        }
        if (e.key === 'PageUp' || e.key === 'PageDown') {
          const older = e.key === 'PageUp';
          if (e.altKey || activeHistoryOffset() > 0 || !termOwnsLivePaging()) {
            e.preventDefault();
            const step = Math.max(8, Math.floor((state.sentTermRows || state.termRows.length || 24) * 0.75));
            if (older || activeHistoryOffset() > 0) {
              scrollTerminalHistoryBy(older ? step : -step);
            }
            return;
          }
        }
        if (activeHistoryOffset() > 0) {
          jumpTerminalToLive();
        }
        if (map[e.key]) {
          e.preventDefault();
          sendTermKey(map[e.key]);
        }
      };
      direct.oninput = () => {
        if (direct.value && state.ws) {
          if (activeHistoryOffset() > 0) {
            jumpTerminalToLive();
          }
          const chunk = direct.value;
          direct.value = '';
          queueDirectInput(chunk);
        }
      };
    }

    // Touch swipe & wheel scrollback over terminal viewport
    const screen = document.getElementById('term-screen');
    if (screen) {
      const pointerCell = (clientX, clientY) => {
        const rect = screen.getBoundingClientRect();
        const cols = Math.max(20, state.termCols || state.sentTermCols || 60);
        const rows = Math.max(5, state.sentTermRows || state.termRows.length || 24);
        const relX = Math.max(0, Math.min(1, (clientX - rect.left) / Math.max(1, rect.width)));
        const relY = Math.max(0, Math.min(1, (clientY - rect.top) / Math.max(1, rect.height)));
        return {
          col: Math.min(cols - 1, Math.floor(relX * cols)),
          row: Math.min(rows - 1, Math.floor(relY * rows)),
        };
      };
      let touchY = null;
      let acc = 0;
      screen.ontouchstart = (e) => {
        if (e.touches.length === 1) { touchY = e.touches[0].clientY; acc = 0; }
      };
      screen.ontouchmove = (e) => {
        if (touchY === null || e.touches.length !== 1 || !state.ws) return;
        const dy = e.touches[0].clientY - touchY;
        touchY = e.touches[0].clientY;
        acc += dy;
        const linePx = state.termFontSize * 1.4;
        if (Math.abs(acc) >= linePx) {
          const steps = Math.trunc(acc / linePx);
          acc -= steps * linePx;
          if (termOwnsLivePaging() && activeHistoryOffset() === 0 && state.termHistoryText === null) {
            const cell = pointerCell(e.touches[0].clientX, e.touches[0].clientY);
            state.ws.send({ type: 'wheel', up: steps > 0, lines: Math.abs(steps), col: cell.col, row: cell.row });
            return;
          }
          // Dragging finger down reveals older scrollback (natural phone scroll).
          scrollTerminalHistoryBy(steps);
        }
      };
      screen.ontouchend = () => { touchY = null; };
      screen.onwheel = (e) => {
        if (!state.ws) return;
        e.preventDefault();
        const up = e.deltaY < 0;
        if (!e.altKey && termOwnsLivePaging() && activeHistoryOffset() === 0 && state.termHistoryText === null) {
          const cell = pointerCell(e.clientX, e.clientY);
          state.ws.send({ type: 'wheel', up, lines: 3, col: cell.col, row: cell.row });
          return;
        }
        scrollTerminalHistoryBy(up ? 3 : -3);
      };
    }
  }

  function bindModalEvents() {
    const backdrop = document.getElementById('modal-backdrop');
    if (!backdrop) return;
    backdrop.onclick = (e) => {
      if (e.target === backdrop) { state.modal = null; render(); }
    };
    document.querySelectorAll('[data-close-modal]').forEach((b) => {
      b.onclick = () => { state.modal = null; render(); };
    });

    const m = state.modal;
    if (!m) return;
    const onClick = (id, fn) => { const el = document.getElementById(id); if (el) el.onclick = fn; };

    if (m.type === 'agent_menu') {
      const s = m.session;
      onClick('menu-open', () => openSession(s));
      onClick('menu-resume', async () => {
        try {
          showToast('Resuming session…');
          const res = await client.rpc('agent.launch', {
            target: s.target_id,
            kind: s.kind,
            path: s.path,
            label: s.raw_label || '',
            resume_id: s.thread || undefined,
            revive: s.id,
            profile: s.parent ? undefined : (s.profile_auto ? 'auto' : (s.profile || undefined)),
          });
          state.modal = null;
          await refreshSnapshot(true);
          const msg = formatResumeSubagentToast(res, 'Session resumed');
          showToast(msg);
          const revived = state.snapshot?.sessions?.find((x) => x.id === res.session_id) || { ...s, id: res.session_id, dead: false };
          openSession(revived);
        } catch (err) { showToast(err.message); }
      });
      onClick('menu-resume-subagents', async () => {
        try {
          showToast('Resuming archived subagents…');
          const res = await client.rpc('agent.resume_subagents', {
            target: s.target_id,
            session_id: s.id,
          });
          state.modal = null;
          await refreshSnapshot(true);
          showToast(formatResumeSubagentToast(res, 'No archived subagents to resume'));
        } catch (err) { showToast(err.message); }
      });
      onClick('menu-rename', () => { state.modal = { type: 'rename', session: s, value: s.raw_label || '' }; render(); });
      onClick('menu-profiles', () => openProfilesModal(s.target_id, s));
      onClick('menu-files', () => { state.modal = null; state.tab = 'files'; loadFiles(s.target_id, s.path); });
      onClick('menu-archive', async () => {
        const perm = s.kind === 'terminal' || s.temporary || s.dead;
        if (!confirm(`${perm ? 'Permanently remove' : 'Archive'} '${s.label}'?`)) return;
        try {
          await client.rpc('agent.archive', { target: s.target_id, session_id: s.id, permanent: perm });
          state.modal = null;
          showToast(perm ? 'Session removed' : 'Session archived');
          refreshSnapshot();
        } catch (err) { showToast(err.message); }
      });
    } else if (m.type === 'rename') {
      const f = document.getElementById('rename-form');
      if (f) f.onsubmit = async (e) => {
        e.preventDefault();
        const label = document.getElementById('rename-input').value;
        try {
          await client.rpc('agent.rename', { target: m.session.target_id, session_id: m.session.id, label });
          state.modal = null;
          showToast('Renamed');
          refreshSnapshot();
        } catch (err) { showToast(err.message); }
      };
    } else if (m.type === 'launch') {
      const tSel = document.getElementById('launch-target');
      if (tSel) tSel.onchange = () => {
        m.target = tSel.value;
        m.profile = '';
        m.profiles = [];
        m.canLoadBalance = false;
        m.autoActive = false;
        m.recommended = null;
        m.browsingDirs = null;
        m.resumes = null;
        loadLaunchProfiles(m.target);
        render();
      };
      document.querySelectorAll('[data-lkind]').forEach((b) => {
        b.onclick = () => { m.kind = b.dataset.lkind; m.resumes = null; m.selectedResume = ''; render(); };
      });
      const pSel = document.getElementById('launch-profile');
      if (pSel) pSel.onchange = () => { m.profile = pSel.value; };
      const pathIn = document.getElementById('launch-path');
      if (pathIn) pathIn.oninput = () => { m.path = pathIn.value; };
      const lblIn = document.getElementById('launch-label');
      if (lblIn) lblIn.oninput = () => { m.label = lblIn.value; };
      const resSel = document.getElementById('launch-resume-sel');
      if (resSel) resSel.onchange = () => { m.selectedResume = resSel.value; render(); };

      onClick('launch-browse', async () => {
        try {
          await fetchDirsCached(m.target, m.path, (entry) => {
            if (state.modal !== m) return;
            m.path = entry.path;
            m.browsingDirs = entry.directories;
            render();
          });
          const up = parentPath(m.path);
          if (up && up !== m.path) {
            fetchDirsCached(m.target, up).catch(() => {});
          }
        } catch (err) {
          if (!m.browsingDirs) m.error = err.message;
          render();
        }
      });
      document.querySelectorAll('[data-bdir]').forEach((b) => {
        b.onclick = async () => {
          const next = b.dataset.bdir === '__up__'
            ? parentPath(m.path)
            : (m.path.replace(/\/+$/, '') + '/' + b.dataset.bdir);
          try {
            await fetchDirsCached(m.target, next, (entry) => {
              if (state.modal !== m) return;
              m.path = entry.path;
              m.browsingDirs = entry.directories;
              render();
            });
            const up = parentPath(m.path);
            if (up && up !== m.path) {
              fetchDirsCached(m.target, up).catch(() => {});
            }
          } catch (err) {
            m.error = err.message;
            render();
          }
        };
      });
      onClick('launch-scan-resumes', async () => {
        try {
          const res = await client.rpc('agent.resumes', { target: m.target, kind: m.kind, path: m.path });
          m.resumes = res.candidates || [];
          if (!m.resumes.length) showToast('No previous history in this folder');
          render();
        } catch (err) { m.error = err.message; render(); }
      });
      onClick('launch-submit', async () => {
        m.busy = true;
        m.error = '';
        render();
        try {
          const res = await client.rpc('agent.launch', {
            target: m.target,
            kind: m.kind,
            path: m.path,
            label: m.label,
            temporary: m.temporary,
            profile: m.kind === 'agy' ? m.profile : undefined,
            resume_id: m.selectedResume || undefined,
          });
          state.modal = null;
          await refreshSnapshot(true);
          const launched = state.snapshot?.sessions?.find((x) => x.id === res.session_id);
          if (launched) openSession(launched);
          else render();
        } catch (err) {
          m.busy = false;
          m.error = err.message;
          render();
        }
      });
    } else if (m.type === 'profiles') {
      onClick('prof-refresh-btn', () => refreshViewedProfiles(true));
      const applyProfileRes = (res) => {
        m.profiles = res.profiles || [];
        m.canLoadBalance = !!res.can_load_balance;
        m.autoActive = !!res.auto_active;
        m.recommended = res.recommended || null;
      };
      document.querySelectorAll('[data-prof-act]').forEach((b) => {
        b.onclick = async () => {
          try {
            const res = await client.rpc('profiles.activate', { target: m.target, name: b.dataset.profAct });
            applyProfileRes(res);
            showToast(b.dataset.profAct === 'auto' ? 'Enabled quota-aware auto load balance' : `Active profile: ${b.dataset.profAct}`);
            render();
          } catch (err) { m.error = err.message; render(); }
        };
      });
      document.querySelectorAll('[data-prof-switch]').forEach((b) => {
        b.onclick = async () => {
          try {
            const extra = m.subagentCount > 0 ? ` (+${m.subagentCount} subagent${m.subagentCount === 1 ? '' : 's'})` : '';
            showToast(`Moving ${m.session.label}${extra} to ${b.dataset.profSwitch}…`);
            const res = await client.rpc('profiles.switch', {
              target: m.target,
              session_id: m.session.id,
              profile: b.dataset.profSwitch,
            });
            state.modal = null;
            await refreshSnapshot(true);
            const moved = state.snapshot?.sessions?.find((x) => x.id === res.session_id);
            if (moved) openSession(moved);
            else render();
          } catch (err) { m.error = err.message; render(); }
        };
      });
      document.querySelectorAll('[data-prof-ren]').forEach((b) => {
        b.onclick = () => {
          const name = b.dataset.profRen;
          m.renamingFrom = m.renamingFrom === name ? null : name;
          m.renameDraft = name;
          m.error = '';
          render();
          const inp = document.querySelector(`[data-prof-ren-input="${CSS.escape(name)}"]`);
          if (inp) { inp.focus(); inp.select(); }
        };
      });
      document.querySelectorAll('[data-prof-ren-cancel]').forEach((b) => {
        b.onclick = () => { m.renamingFrom = null; m.renameDraft = ''; m.error = ''; render(); };
      });
      document.querySelectorAll('[data-prof-ren-form]').forEach((formEl) => {
        formEl.onsubmit = async (e) => {
          e.preventDefault();
          const from = formEl.dataset.profRenForm;
          const inp = formEl.querySelector('input');
          const to = (inp ? inp.value : '').trim();
          if (!to || to === from) { m.renamingFrom = null; render(); return; }
          try {
            const res = await client.rpc('profiles.rename', { target: m.target, from, to });
            applyProfileRes(res);
            m.renamingFrom = null;
            m.renameDraft = '';
            m.error = '';
            showToast(`Renamed profile ${from} → ${to}`);
            refreshSnapshot();
            render();
          } catch (err) { m.error = err.message; render(); }
        };
      });
      document.querySelectorAll('[data-prof-del]').forEach((b) => {
        b.onclick = async () => {
          const name = b.dataset.profDel;
          if (!confirm(`Delete Agy profile '${name}' and its conversations?`)) return;
          try {
            const res = await client.rpc('profiles.delete', { target: m.target, name });
            applyProfileRes(res);
            showToast(`Deleted profile ${name}`);
            render();
          } catch (err) { m.error = err.message; render(); }
        };
      });
      const cf = document.getElementById('prof-create-form');
      if (cf) cf.onsubmit = async (e) => {
        e.preventDefault();
        const name = document.getElementById('prof-new-name').value.trim();
        if (!name) return;
        try {
          const res = await client.rpc('profiles.create', { target: m.target, name });
          applyProfileRes(res);
          m.newName = '';
          showToast(`Created profile ${name}`);
          render();
        } catch (err) { m.error = err.message; render(); }
      };
    } else if (m.type === 'board_post') {
      const bf = document.getElementById('board-post-form');
      if (bf) bf.onsubmit = async (e) => {
        e.preventDefault();
        const scope = document.getElementById('board-post-scope').value;
        const text = document.getElementById('board-post-text').value;
        try {
          await client.rpc('board.post', { scope, text });
          state.modal = null;
          showToast('Posted to board');
          loadBoard();
        } catch (err) { showToast(err.message); }
      };
    } else if (m.type === 'security') {
      onClick('btn-copy-share', () => {
        const inp = document.getElementById('share-url-input');
        if (inp) {
          inp.select();
          try { document.execCommand('copy'); } catch (_) {}
          if (navigator.clipboard) navigator.clipboard.writeText(inp.value).catch(() => {});
          showToast('Copied quick-connect link');
        }
      });
      onClick('btn-logout', logout);
    }
  }

  // Keep terminal dimensions synced when keyboard opens/closes or phone rotates.
  let resizeDebounce = null;
  const onViewportResize = () => {
    if (!state.activeSession) return;
    if (resizeDebounce) clearTimeout(resizeDebounce);
    resizeDebounce = setTimeout(resizeActiveTerminal, 120);
  };
  window.addEventListener('resize', onViewportResize);
  if (window.visualViewport) {
    window.visualViewport.addEventListener('resize', onViewportResize);
  }
  window.addEventListener('hashchange', () => {
    if (!state.unlocked && location.hash && location.hash.includes('k=')) {
      boot();
    }
  });

  boot();
})();
