// Pure-JS RFC 8439 ChaCha20-Poly1305, SHA-256, HMAC-SHA256, HKDF-SHA256,
// and PBKDF2-HMAC-SHA256. Zero WebCrypto (`crypto.subtle`) dependency so E2EE
// works identically on plain HTTP IPv6 origins (http://[240e:...]:8765) in
// iOS Safari, Android Chrome, and desktop browsers.
(function (root) {
  'use strict';

  const encoder = new TextEncoder();
  const decoder = new TextDecoder();

  function utf8(str) {
    return typeof str === 'string' ? encoder.encode(str) : str;
  }

  function randomBytes(len) {
    const buf = new Uint8Array(len);
    if (typeof globalThis.crypto !== 'undefined' && globalThis.crypto.getRandomValues) {
      globalThis.crypto.getRandomValues(buf);
      return buf;
    }
    // Node.js fallback for tests
    if (typeof require === 'function') {
      const nodeCrypto = require('crypto');
      return new Uint8Array(nodeCrypto.randomBytes(len));
    }
    throw new Error('No CSPRNG available');
  }

  function concatBytes(...arrays) {
    let total = 0;
    for (const a of arrays) total += a.length;
    const out = new Uint8Array(total);
    let offset = 0;
    for (const a of arrays) {
      out.set(a, offset);
      offset += a.length;
    }
    return out;
  }

  function u64be(n) {
    const out = new Uint8Array(8);
    let v = BigInt(n);
    for (let i = 7; i >= 0; i--) {
      out[i] = Number(v & 0xffn);
      v >>= 8n;
    }
    return out;
  }

  function readU64be(buf, offset) {
    let v = 0n;
    for (let i = 0; i < 8; i++) {
      v = (v << 8n) | BigInt(buf[offset + i]);
    }
    return v;
  }

  function u64le(n) {
    const out = new Uint8Array(8);
    let v = BigInt(n);
    for (let i = 0; i < 8; i++) {
      out[i] = Number(v & 0xffn);
      v >>= 8n;
    }
    return out;
  }

  // -------------------------------------------------------------------------
  // Base64URL (unpadded) & Standard Base64
  // -------------------------------------------------------------------------
  const B64URL = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';

  function b64urlEncode(bytes) {
    let out = '';
    for (let i = 0; i < bytes.length; i += 3) {
      const b0 = bytes[i];
      const b1 = i + 1 < bytes.length ? bytes[i + 1] : 0;
      const b2 = i + 2 < bytes.length ? bytes[i + 2] : 0;
      const triple = (b0 << 16) | (b1 << 8) | b2;
      out += B64URL[(triple >> 18) & 63];
      out += B64URL[(triple >> 12) & 63];
      if (i + 1 < bytes.length) out += B64URL[(triple >> 6) & 63];
      if (i + 2 < bytes.length) out += B64URL[triple & 63];
    }
    return out;
  }

  function b64urlDecode(str) {
    const clean = str.trim().replace(/=+$/, '');
    const vals = new Uint8Array(clean.length);
    for (let i = 0; i < clean.length; i++) {
      const c = clean.charCodeAt(i);
      let v;
      if (c >= 65 && c <= 90) v = c - 65;
      else if (c >= 97 && c <= 122) v = c - 97 + 26;
      else if (c >= 48 && c <= 57) v = c - 48 + 52;
      else if (c === 45 || c === 43) v = 62;
      else if (c === 95 || c === 47) v = 63;
      else throw new Error('Invalid base64 character');
      vals[i] = v;
    }
    if (vals.length % 4 === 1) throw new Error('Invalid base64 length');
    const out = new Uint8Array(Math.floor((vals.length * 3) / 4));
    let j = 0;
    for (let i = 0; i < vals.length; i += 4) {
      const v0 = vals[i];
      const v1 = vals[i + 1];
      out[j++] = (v0 << 2) | (v1 >> 4);
      if (i + 2 < vals.length) {
        const v2 = vals[i + 2];
        out[j++] = ((v1 & 0x0f) << 4) | (v2 >> 2);
        if (i + 3 < vals.length) {
          const v3 = vals[i + 3];
          out[j++] = ((v2 & 0x03) << 6) | v3;
        }
      }
    }
    return out;
  }

  // -------------------------------------------------------------------------
  // SHA-256, HMAC-SHA256, HKDF-SHA256, PBKDF2-HMAC-SHA256
  // -------------------------------------------------------------------------
  const SHA256_K = new Uint32Array([
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
  ]);

  function sha256(data) {
    const msg = utf8(data);
    const len = msg.length;
    const bitLen = BigInt(len) * 8n;
    const paddedLen = Math.ceil((len + 9) / 64) * 64;
    const padded = new Uint8Array(paddedLen);
    padded.set(msg);
    padded[len] = 0x80;
    const view = new DataView(padded.buffer);
    view.setUint32(paddedLen - 8, Number((bitLen >> 32n) & 0xffffffffn), false);
    view.setUint32(paddedLen - 4, Number(bitLen & 0xffffffffn), false);

    let h0 = 0x6a09e667, h1 = 0xbb67ae85, h2 = 0x3c6ef372, h3 = 0xa54ff53a;
    let h4 = 0x510e527f, h5 = 0x9b05688c, h6 = 0x1f83d9ab, h7 = 0x5be0cd19;
    const w = new Uint32Array(64);

    for (let off = 0; off < paddedLen; off += 64) {
      for (let i = 0; i < 16; i++) w[i] = view.getUint32(off + i * 4, false);
      for (let i = 16; i < 64; i++) {
        const w15 = w[i - 15], w2 = w[i - 2];
        const s0 = ((w15 >>> 7) | (w15 << 25)) ^ ((w15 >>> 18) | (w15 << 14)) ^ (w15 >>> 3);
        const s1 = ((w2 >>> 17) | (w2 << 15)) ^ ((w2 >>> 19) | (w2 << 13)) ^ (w2 >>> 10);
        w[i] = (w[i - 16] + s0 + w[i - 7] + s1) >>> 0;
      }
      let a = h0, b = h1, c = h2, d = h3, e = h4, f = h5, g = h6, h = h7;
      for (let i = 0; i < 64; i++) {
        const S1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
        const ch = (e & f) ^ (~e & g);
        const temp1 = (h + S1 + ch + SHA256_K[i] + w[i]) >>> 0;
        const S0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
        const maj = (a & b) ^ (a & c) ^ (b & c);
        const temp2 = (S0 + maj) >>> 0;
        h = g; g = f; f = e; e = (d + temp1) >>> 0;
        d = c; c = b; b = a; a = (temp1 + temp2) >>> 0;
      }
      h0 = (h0 + a) >>> 0; h1 = (h1 + b) >>> 0; h2 = (h2 + c) >>> 0; h3 = (h3 + d) >>> 0;
      h4 = (h4 + e) >>> 0; h5 = (h5 + f) >>> 0; h6 = (h6 + g) >>> 0; h7 = (h7 + h) >>> 0;
    }
    const out = new Uint8Array(32);
    const dv = new DataView(out.buffer);
    dv.setUint32(0, h0, false); dv.setUint32(4, h1, false);
    dv.setUint32(8, h2, false); dv.setUint32(12, h3, false);
    dv.setUint32(16, h4, false); dv.setUint32(20, h5, false);
    dv.setUint32(24, h6, false); dv.setUint32(28, h7, false);
    return out;
  }

  function hmacSha256(key, msg) {
    const kBytes = utf8(key);
    const mBytes = utf8(msg);
    const blockKey = new Uint8Array(64);
    if (kBytes.length > 64) blockKey.set(sha256(kBytes));
    else blockKey.set(kBytes);

    const ipad = new Uint8Array(64 + mBytes.length);
    const opad = new Uint8Array(64 + 32);
    for (let i = 0; i < 64; i++) {
      ipad[i] = blockKey[i] ^ 0x36;
      opad[i] = blockKey[i] ^ 0x5c;
    }
    ipad.set(mBytes, 64);
    opad.set(sha256(ipad), 64);
    return sha256(opad);
  }

  function hkdfExtract(salt, ikm) {
    const s = salt && salt.length ? salt : new Uint8Array(32);
    return hmacSha256(s, ikm);
  }

  function hkdfExpand32(prk, info) {
    const infoBytes = utf8(info);
    const input = new Uint8Array(infoBytes.length + 1);
    input.set(infoBytes);
    input[infoBytes.length] = 1;
    return hmacSha256(prk, input);
  }

  function pbkdf2HmacSha256_32(password, salt, iterations) {
    const pw = utf8(password);
    const s = utf8(salt);
    const saltBlock = new Uint8Array(s.length + 4);
    saltBlock.set(s);
    saltBlock[s.length + 3] = 1;
    let u = hmacSha256(pw, saltBlock);
    const out = new Uint8Array(u);
    const iters = Math.max(1, iterations | 0);
    for (let i = 1; i < iters; i++) {
      u = hmacSha256(pw, u);
      for (let j = 0; j < 32; j++) out[j] ^= u[j];
    }
    return out;
  }

  // -------------------------------------------------------------------------
  // ChaCha20-Poly1305 (RFC 8439)
  // -------------------------------------------------------------------------
  function rotl32(v, n) {
    return ((v << n) | (v >>> (32 - n))) >>> 0;
  }

  function qr(s, a, b, c, d) {
    s[a] = (s[a] + s[b]) >>> 0; s[d] = rotl32(s[d] ^ s[a], 16);
    s[c] = (s[c] + s[d]) >>> 0; s[b] = rotl32(s[b] ^ s[c], 12);
    s[a] = (s[a] + s[b]) >>> 0; s[d] = rotl32(s[d] ^ s[a], 8);
    s[c] = (s[c] + s[d]) >>> 0; s[b] = rotl32(s[b] ^ s[c], 7);
  }

  function readLe32(b, off) {
    return (b[off] | (b[off + 1] << 8) | (b[off + 2] << 16) | (b[off + 3] << 24)) >>> 0;
  }

  function chacha20Block(key, counter, nonce) {
    const init = new Uint32Array(16);
    init[0] = 0x61707865;
    init[1] = 0x3320646e;
    init[2] = 0x79622d32;
    init[3] = 0x6b206574;
    for (let i = 0; i < 8; i++) init[4 + i] = readLe32(key, i * 4);
    init[12] = counter >>> 0;
    init[13] = readLe32(nonce, 0);
    init[14] = readLe32(nonce, 4);
    init[15] = readLe32(nonce, 8);

    const state = new Uint32Array(init);
    for (let i = 0; i < 10; i++) {
      qr(state, 0, 4, 8, 12); qr(state, 1, 5, 9, 13); qr(state, 2, 6, 10, 14); qr(state, 3, 7, 11, 15);
      qr(state, 0, 5, 10, 15); qr(state, 1, 6, 11, 12); qr(state, 2, 7, 8, 13); qr(state, 3, 4, 9, 14);
    }
    const out = new Uint8Array(64);
    const dv = new DataView(out.buffer);
    for (let i = 0; i < 16; i++) {
      dv.setUint32(i * 4, (state[i] + init[i]) >>> 0, true);
    }
    return out;
  }

  function chacha20Xor(key, counter, nonce, data) {
    const out = new Uint8Array(data.length);
    let blk = counter >>> 0;
    for (let off = 0; off < data.length; off += 64) {
      const ks = chacha20Block(key, blk, nonce);
      const end = Math.min(64, data.length - off);
      for (let i = 0; i < end; i++) out[off + i] = data[off + i] ^ ks[i];
      blk = (blk + 1) >>> 0;
    }
    return out;
  }

  const POLY_P = (1n << 130n) - 5n;

  function leBytesToBigInt(bytes, start, len) {
    let acc = 0n;
    for (let i = len - 1; i >= 0; i--) {
      acc = (acc << 8n) | BigInt(bytes[start + i]);
    }
    return acc;
  }

  function poly1305(otk, msg) {
    const rBytes = new Uint8Array(otk.subarray(0, 16));
    rBytes[3] &= 15; rBytes[7] &= 15; rBytes[11] &= 15; rBytes[15] &= 15;
    rBytes[4] &= 252; rBytes[8] &= 252; rBytes[12] &= 252;
    const r = leBytesToBigInt(rBytes, 0, 16);
    const s = leBytesToBigInt(otk, 16, 16);

    let acc = 0n;
    for (let off = 0; off < msg.length; off += 16) {
      const len = Math.min(16, msg.length - off);
      const n = leBytesToBigInt(msg, off, len) + (1n << BigInt(len * 8));
      acc = ((acc + n) * r) % POLY_P;
    }
    acc = (acc + s) & ((1n << 128n) - 1n);
    const tag = new Uint8Array(16);
    for (let i = 0; i < 16; i++) {
      tag[i] = Number((acc >> BigInt(i * 8)) & 0xffn);
    }
    return tag;
  }

  function pad16(len) {
    const rem = len % 16;
    return rem === 0 ? new Uint8Array(0) : new Uint8Array(16 - rem);
  }

  function aeadTag(otk, aad, ciphertext) {
    const macData = concatBytes(
      aad,
      pad16(aad.length),
      ciphertext,
      pad16(ciphertext.length),
      u64le(aad.length),
      u64le(ciphertext.length)
    );
    return poly1305(otk, macData);
  }

  function ctEq(a, b) {
    if (a.length !== b.length) return false;
    let diff = 0;
    for (let i = 0; i < a.length; i++) diff |= a[i] ^ b[i];
    return diff === 0;
  }

  function aeadSeal(key, nonce, aad, plaintext) {
    const aadBytes = utf8(aad);
    const ptBytes = utf8(plaintext);
    const otk = chacha20Block(key, 0, nonce).subarray(0, 32);
    const ct = chacha20Xor(key, 1, nonce, ptBytes);
    const tag = aeadTag(otk, aadBytes, ct);
    return concatBytes(ct, tag);
  }

  function aeadOpen(key, nonce, aad, ciphertextAndTag) {
    if (ciphertextAndTag.length < 16) throw new Error('Ciphertext truncated');
    const aadBytes = utf8(aad);
    const split = ciphertextAndTag.length - 16;
    const ct = ciphertextAndTag.subarray(0, split);
    const tag = ciphertextAndTag.subarray(split);
    const otk = chacha20Block(key, 0, nonce).subarray(0, 32);
    const expected = aeadTag(otk, aadBytes, ct);
    if (!ctEq(tag, expected)) throw new Error('Authentication tag mismatch');
    return chacha20Xor(key, 1, nonce, ct);
  }

  function rpcAad(prefix, sessionId, seq) {
    return concatBytes(utf8(prefix + ':' + sessionId), u64be(seq));
  }

  const api = {
    utf8,
    decodeUtf8: (b) => decoder.decode(b),
    randomBytes,
    concatBytes,
    u64be,
    readU64be,
    b64urlEncode,
    b64urlDecode,
    sha256,
    hmacSha256,
    hkdfExtract,
    hkdfExpand32,
    pbkdf2HmacSha256_32,
    aeadSeal,
    aeadOpen,
    rpcAad,
  };

  if (typeof module !== 'undefined' && module.exports) {
    module.exports = api;
  } else {
    root.MuxloomCrypto = api;
  }
})(typeof globalThis !== 'undefined' ? globalThis : this);
