/**
 * Zero-dependency RFB 3.8 (VNC over WebSocket) client for Canvas 2D.
 *
 * Supports:
 * - Handshake RFB 3.3 / 3.7 / 3.8 with SecurityType None (1)
 * - 32bpp RGBA pixel format (matches Canvas ImageData byte order)
 * - Encodings: CopyRect (1), Hextile (5), Raw (0), DesktopSize (-223)
 * - Pointer (mouse/wheel/touch), Keyboard (X11 keysym), Clipboard (CutText)
 */

export type RfbStatus = "connecting" | "connected" | "disconnected" | "error";

export interface RfbCallbacks {
  onStatus?: (status: RfbStatus, detail?: string) => void;
  onResize?: (width: number, height: number) => void;
  onName?: (name: string) => void;
  onClipboard?: (text: string) => void;
}

class ByteQueue {
  private buf = new Uint8Array(65536);
  private head = 0;
  private tail = 0;

  get length(): number {
    return this.tail - this.head;
  }

  push(chunk: Uint8Array): void {
    if (chunk.length === 0) return;
    const needed = this.length + chunk.length;
    if (needed > this.buf.length) {
      let cap = this.buf.length * 2;
      while (cap < needed) cap *= 2;
      const next = new Uint8Array(cap);
      next.set(this.buf.subarray(this.head, this.tail), 0);
      this.tail = this.length;
      this.head = 0;
      this.buf = next;
    } else if (this.tail + chunk.length > this.buf.length) {
      this.buf.copyWithin(0, this.head, this.tail);
      this.tail = this.length;
      this.head = 0;
    }
    this.buf.set(chunk, this.tail);
    this.tail += chunk.length;
  }

  peekU8(offset = 0): number {
    return this.buf[this.head + offset];
  }

  peekU16(offset = 0): number {
    const i = this.head + offset;
    return (this.buf[i] << 8) | this.buf[i + 1];
  }

  peekU32(offset = 0): number {
    const i = this.head + offset;
    return (
      ((this.buf[i] << 24) |
        (this.buf[i + 1] << 16) |
        (this.buf[i + 2] << 8) |
        this.buf[i + 3]) >>>
      0
    );
  }

  peekI32(offset = 0): number {
    const i = this.head + offset;
    return (
      (this.buf[i] << 24) |
      (this.buf[i + 1] << 16) |
      (this.buf[i + 2] << 8) |
      this.buf[i + 3]
    );
  }

  slice(offset: number, len: number): Uint8Array {
    return this.buf.subarray(this.head + offset, this.head + offset + len);
  }

  consume(n: number): void {
    this.head += n;
    if (this.head === this.tail) {
      this.head = 0;
      this.tail = 0;
    }
  }

  clear(): void {
    this.head = 0;
    this.tail = 0;
  }
}

type HandshakeState =
  | "version"
  | "sec_types"
  | "sec_types_list"
  | "sec_result"
  | "sec_reason"
  | "sec_33"
  | "server_init"
  | "server_init_name"
  | "normal";

export class RfbClient {
  private ws: WebSocket | null = null;
  private q = new ByteQueue();
  private state: HandshakeState = "version";
  private protoMinor = 8;
  private secCount = 0;
  private initNameLen = 0;

  private canvas: HTMLCanvasElement;
  private ctx: CanvasRenderingContext2D;
  private cb: RfbCallbacks;

  width = 0;
  height = 0;
  private fbPendingRects = 0;
  private activeRect: {
    x: number;
    y: number;
    w: number;
    h: number;
    enc: number;
  } | null = null;
  private hextileState: {
    tx: number;
    ty: number;
    bg: string;
    fg: string;
  } | null = null;

  private closed = false;
  private fbuRequested = false;

  constructor(canvas: HTMLCanvasElement, cb: RfbCallbacks = {}) {
    this.canvas = canvas;
    const ctx = canvas.getContext("2d", { alpha: false });
    if (!ctx) throw new Error("Canvas 2D context unavailable");
    this.ctx = ctx;
    this.cb = cb;
  }

  connect(url: string): void {
    this.disconnect();
    this.closed = false;
    this.q.clear();
    this.state = "version";
    this.fbPendingRects = 0;
    this.activeRect = null;
    this.hextileState = null;
    this.fbuRequested = false;
    this.cb.onStatus?.("connecting");

    const ws = new WebSocket(url);
    ws.binaryType = "arraybuffer";
    this.ws = ws;

    ws.onmessage = (ev) => {
      if (this.ws !== ws || this.closed) return;
      if (ev.data instanceof ArrayBuffer) {
        this.q.push(new Uint8Array(ev.data));
        try {
          this.pump();
        } catch (err) {
          this.fail(err instanceof Error ? err.message : String(err));
        }
      }
    };

    ws.onerror = () => {
      if (this.ws !== ws || this.closed) return;
      this.cb.onStatus?.("error", "WebSocket 连接失败");
    };

    ws.onclose = (ev) => {
      if (this.ws !== ws) return;
      this.ws = null;
      if (!this.closed) {
        this.cb.onStatus?.(
          "disconnected",
          ev.reason ||
            (ev.code === 1000 ? undefined : `连接已关闭 (${ev.code})`),
        );
      }
    };
  }

  disconnect(): void {
    this.closed = true;
    const ws = this.ws;
    this.ws = null;
    if (
      ws &&
      (ws.readyState === WebSocket.OPEN ||
        ws.readyState === WebSocket.CONNECTING)
    ) {
      ws.close(1000);
    }
    this.q.clear();
  }

  sendPointer(x: number, y: number, mask: number): void {
    if (!this.isReady()) return;
    const cx = Math.max(0, Math.min(this.width - 1, Math.round(x)));
    const cy = Math.max(0, Math.min(this.height - 1, Math.round(y)));
    const msg = new Uint8Array(6);
    msg[0] = 5;
    msg[1] = mask & 0xff;
    msg[2] = (cx >> 8) & 0xff;
    msg[3] = cx & 0xff;
    msg[4] = (cy >> 8) & 0xff;
    msg[5] = cy & 0xff;
    this.sendRaw(msg);
  }

  sendKey(keysym: number, down: boolean): void {
    if (!this.isReady()) return;
    const msg = new Uint8Array(8);
    msg[0] = 4;
    msg[1] = down ? 1 : 0;
    msg[4] = (keysym >>> 24) & 0xff;
    msg[5] = (keysym >>> 16) & 0xff;
    msg[6] = (keysym >>> 8) & 0xff;
    msg[7] = keysym & 0xff;
    this.sendRaw(msg);
  }

  sendClipboard(text: string): void {
    if (!this.isReady()) return;
    const bytes = new Uint8Array(text.length);
    for (let i = 0; i < text.length; i++) {
      const code = text.charCodeAt(i);
      bytes[i] = code <= 0xff ? code : 0x3f;
    }
    const msg = new Uint8Array(8 + bytes.length);
    msg[0] = 6;
    const len = bytes.length;
    msg[4] = (len >>> 24) & 0xff;
    msg[5] = (len >>> 16) & 0xff;
    msg[6] = (len >>> 8) & 0xff;
    msg[7] = len & 0xff;
    msg.set(bytes, 8);
    this.sendRaw(msg);
  }

  requestFullRefresh(): void {
    if (!this.isReady()) return;
    this.sendFramebufferUpdateRequest(false);
  }

  private isReady(): boolean {
    return (
      !this.closed &&
      this.state === "normal" &&
      this.ws?.readyState === WebSocket.OPEN
    );
  }

  private sendRaw(data: Uint8Array): void {
    if (this.ws?.readyState === WebSocket.OPEN) {
      this.ws.send(data as BufferSource);
    }
  }

  private fail(detail: string): void {
    this.cb.onStatus?.("error", detail);
    this.disconnect();
  }

  private pump(): void {
    while (!this.closed) {
      if (this.state === "version") {
        if (this.q.length < 12) return;
        const ver = ascii(this.q.slice(0, 12));
        this.q.consume(12);
        const match = /^RFB (\d{3})\.(\d{3})\n$/.exec(ver);
        if (!match) {
          this.fail(`不支持的 VNC 协议版本：${ver.trim()}`);
          return;
        }
        const minor = parseInt(match[2], 10);
        if (minor >= 8) {
          this.protoMinor = 8;
          this.sendRaw(encodeAscii("RFB 003.008\n"));
          this.state = "sec_types";
        } else if (minor >= 7) {
          this.protoMinor = 7;
          this.sendRaw(encodeAscii("RFB 003.007\n"));
          this.state = "sec_types";
        } else {
          this.protoMinor = 3;
          this.sendRaw(encodeAscii("RFB 003.003\n"));
          this.state = "sec_33";
        }
        continue;
      }

      if (this.state === "sec_33") {
        if (this.q.length < 4) return;
        const secType = this.q.peekU32(0);
        this.q.consume(4);
        if (secType === 0) {
          this.state = "sec_reason";
          continue;
        }
        if (secType !== 1) {
          this.fail(`不支持的 VNC 认证类型：${secType}`);
          return;
        }
        this.sendClientInit();
        continue;
      }

      if (this.state === "sec_types") {
        if (this.q.length < 1) return;
        this.secCount = this.q.peekU8(0);
        this.q.consume(1);
        if (this.secCount === 0) {
          this.state = "sec_reason";
        } else {
          this.state = "sec_types_list";
        }
        continue;
      }

      if (this.state === "sec_types_list") {
        if (this.q.length < this.secCount) return;
        const types = this.q.slice(0, this.secCount);
        const hasNone = types.includes(1);
        this.q.consume(this.secCount);
        if (!hasNone) {
          this.fail("VNC 服务端要求密码认证，当前桥接仅支持本机无密码模式");
          return;
        }
        this.sendRaw(new Uint8Array([1]));
        if (this.protoMinor >= 8) {
          this.state = "sec_result";
        } else {
          this.sendClientInit();
        }
        continue;
      }

      if (this.state === "sec_result") {
        if (this.q.length < 4) return;
        const code = this.q.peekU32(0);
        this.q.consume(4);
        if (code !== 0) {
          this.state = "sec_reason";
          continue;
        }
        this.sendClientInit();
        continue;
      }

      if (this.state === "sec_reason") {
        if (this.q.length < 4) return;
        const len = this.q.peekU32(0);
        if (this.q.length < 4 + len) return;
        const reason = new TextDecoder().decode(this.q.slice(4, len));
        this.q.consume(4 + len);
        this.fail(reason || "VNC 握手失败");
        return;
      }

      if (this.state === "server_init") {
        if (this.q.length < 24) return;
        this.width = this.q.peekU16(0);
        this.height = this.q.peekU16(2);
        this.initNameLen = this.q.peekU32(20);
        this.q.consume(24);
        this.state = "server_init_name";
        continue;
      }

      if (this.state === "server_init_name") {
        if (this.q.length < this.initNameLen) return;
        const name = new TextDecoder().decode(
          this.q.slice(0, this.initNameLen),
        );
        this.q.consume(this.initNameLen);
        this.resizeCanvas(this.width, this.height);
        this.sendSetPixelFormat();
        this.sendSetEncodings();
        this.state = "normal";
        this.cb.onName?.(name);
        this.cb.onStatus?.("connected");
        this.sendFramebufferUpdateRequest(false);
        continue;
      }

      // Normal RFB server->client message loop
      if (!this.pumpNormal()) return;
    }
  }

  private sendClientInit(): void {
    this.sendRaw(new Uint8Array([1])); // shared = true
    this.state = "server_init";
  }

  private resizeCanvas(w: number, h: number): void {
    this.width = w;
    this.height = h;
    if (this.canvas.width !== w || this.canvas.height !== h) {
      this.canvas.width = w;
      this.canvas.height = h;
    }
    this.cb.onResize?.(w, h);
  }

  private sendSetPixelFormat(): void {
    // 32bpp RGBA little-endian: byte 0 = R, byte 1 = G, byte 2 = B, byte 3 = pad
    const msg = new Uint8Array(20);
    msg[0] = 0; // SetPixelFormat
    msg[4] = 32; // bits-per-pixel
    msg[5] = 24; // depth
    msg[6] = 0; // big-endian = false
    msg[7] = 1; // true-colour = true
    msg[8] = 0;
    msg[9] = 255; // red-max = 255
    msg[10] = 0;
    msg[11] = 255; // green-max = 255
    msg[12] = 0;
    msg[13] = 255; // blue-max = 255
    msg[14] = 0; // red-shift
    msg[15] = 8; // green-shift
    msg[16] = 16; // blue-shift
    this.sendRaw(msg);
  }

  private sendSetEncodings(): void {
    const encs = [1, 5, 0, -223]; // CopyRect, Hextile, Raw, DesktopSize
    const msg = new Uint8Array(4 + encs.length * 4);
    msg[0] = 2; // SetEncodings
    msg[2] = (encs.length >> 8) & 0xff;
    msg[3] = encs.length & 0xff;
    for (let i = 0; i < encs.length; i++) {
      const v = encs[i];
      const o = 4 + i * 4;
      msg[o] = (v >>> 24) & 0xff;
      msg[o + 1] = (v >>> 16) & 0xff;
      msg[o + 2] = (v >>> 8) & 0xff;
      msg[o + 3] = v & 0xff;
    }
    this.sendRaw(msg);
  }

  private sendFramebufferUpdateRequest(incremental: boolean): void {
    if (this.width === 0 || this.height === 0) return;
    const msg = new Uint8Array(10);
    msg[0] = 3; // FramebufferUpdateRequest
    msg[1] = incremental ? 1 : 0;
    msg[6] = (this.width >> 8) & 0xff;
    msg[7] = this.width & 0xff;
    msg[8] = (this.height >> 8) & 0xff;
    msg[9] = this.height & 0xff;
    this.fbuRequested = true;
    this.sendRaw(msg);
  }

  private pumpNormal(): boolean {
    if (this.activeRect) {
      return this.pumpRectData();
    }

    if (this.fbPendingRects > 0) {
      if (this.q.length < 12) return false;
      const x = this.q.peekU16(0);
      const y = this.q.peekU16(2);
      const w = this.q.peekU16(4);
      const h = this.q.peekU16(6);
      const enc = this.q.peekI32(8);
      this.q.consume(12);
      this.activeRect = { x, y, w, h, enc };
      if (enc === 5) {
        this.hextileState = { tx: 0, ty: 0, bg: "#000", fg: "#fff" };
      }
      return true;
    }

    if (this.q.length < 1) return false;
    const msgType = this.q.peekU8(0);

    if (msgType === 0) {
      // FramebufferUpdate
      if (this.q.length < 4) return false;
      this.fbPendingRects = this.q.peekU16(2);
      this.q.consume(4);
      this.fbuRequested = false;
      if (this.fbPendingRects === 0) {
        this.sendFramebufferUpdateRequest(true);
      }
      return true;
    }

    if (msgType === 1) {
      // SetColourMapEntries
      if (this.q.length < 6) return false;
      const count = this.q.peekU16(4);
      const total = 6 + count * 6;
      if (this.q.length < total) return false;
      this.q.consume(total);
      return true;
    }

    if (msgType === 2) {
      // Bell
      this.q.consume(1);
      return true;
    }

    if (msgType === 3) {
      // ServerCutText
      if (this.q.length < 8) return false;
      const len = this.q.peekU32(4);
      if (this.q.length < 8 + len) return false;
      const raw = this.q.slice(8, len);
      let text = "";
      for (let i = 0; i < raw.length; i++) {
        text += String.fromCharCode(raw[i]);
      }
      this.q.consume(8 + len);
      this.cb.onClipboard?.(text);
      return true;
    }

    this.fail(`收到未知 RFB 消息类型：${msgType}`);
    return false;
  }

  private finishRect(): void {
    this.activeRect = null;
    this.hextileState = null;
    this.fbPendingRects -= 1;
    if (this.fbPendingRects === 0 && !this.fbuRequested) {
      this.sendFramebufferUpdateRequest(true);
    }
  }

  private pumpRectData(): boolean {
    const rect = this.activeRect!;
    const { x, y, w, h, enc } = rect;

    if (enc === -223) {
      // DesktopSize pseudo-encoding
      this.resizeCanvas(w, h);
      this.finishRect();
      return true;
    }

    if (enc === 0) {
      // Raw encoding
      const needed = w * h * 4;
      if (this.q.length < needed) return false;
      if (w > 0 && h > 0) {
        const img = this.ctx.createImageData(w, h);
        const src = this.q.slice(0, needed);
        img.data.set(src);
        for (let i = 3; i < needed; i += 4) {
          img.data[i] = 255;
        }
        this.ctx.putImageData(img, x, y);
      }
      this.q.consume(needed);
      this.finishRect();
      return true;
    }

    if (enc === 1) {
      // CopyRect
      if (this.q.length < 4) return false;
      const srcX = this.q.peekU16(0);
      const srcY = this.q.peekU16(2);
      this.q.consume(4);
      if (w > 0 && h > 0) {
        this.ctx.drawImage(this.canvas, srcX, srcY, w, h, x, y, w, h);
      }
      this.finishRect();
      return true;
    }

    if (enc === 5) {
      // Hextile encoding — decode tile by tile with exact byte lookahead
      return this.pumpHextile(rect);
    }

    this.fail(`不支持的 VNC 编码格式：${enc}`);
    return false;
  }

  private pumpHextile(rect: {
    x: number;
    y: number;
    w: number;
    h: number;
  }): boolean {
    const st = this.hextileState!;
    if (rect.w === 0 || rect.h === 0) {
      this.finishRect();
      return true;
    }

    while (st.ty < rect.h) {
      const th = Math.min(16, rect.h - st.ty);
      while (st.tx < rect.w) {
        const tw = Math.min(16, rect.w - st.tx);
        if (this.q.length < 1) return false;

        const sub = this.q.peekU8(0);
        let pos = 1;

        if (sub & 1) {
          // Raw tile
          const rawLen = tw * th * 4;
          if (this.q.length < pos + rawLen) return false;
          const img = this.ctx.createImageData(tw, th);
          img.data.set(this.q.slice(pos, rawLen));
          for (let i = 3; i < rawLen; i += 4) img.data[i] = 255;
          this.ctx.putImageData(img, rect.x + st.tx, rect.y + st.ty);
          this.q.consume(pos + rawLen);
        } else {
          // Calculate full tile byte length first before mutating state
          let bg = st.bg;
          let fg = st.fg;
          if (sub & 2) {
            if (this.q.length < pos + 4) return false;
            bg = rgbAt(this.q, pos);
            pos += 4;
          }
          if (sub & 4) {
            if (this.q.length < pos + 4) return false;
            fg = rgbAt(this.q, pos);
            pos += 4;
          }
          let nSub = 0;
          const coloured = (sub & 16) !== 0;
          if (sub & 8) {
            if (this.q.length < pos + 1) return false;
            nSub = this.q.peekU8(pos);
            pos += 1;
            const subBytes = nSub * (coloured ? 6 : 2);
            if (this.q.length < pos + subBytes) return false;
          }

          // All bytes for this tile are present — commit and draw
          st.bg = bg;
          st.fg = fg;
          const baseX = rect.x + st.tx;
          const baseY = rect.y + st.ty;
          this.ctx.fillStyle = bg;
          this.ctx.fillRect(baseX, baseY, tw, th);

          if (nSub > 0) {
            let sp = pos;
            if (!coloured) this.ctx.fillStyle = fg;
            for (let i = 0; i < nSub; i++) {
              if (coloured) {
                this.ctx.fillStyle = rgbAt(this.q, sp);
                sp += 4;
              }
              const xy = this.q.peekU8(sp);
              const wh = this.q.peekU8(sp + 1);
              sp += 2;
              const sx = (xy >> 4) & 0x0f;
              const sy = xy & 0x0f;
              const sw = ((wh >> 4) & 0x0f) + 1;
              const sh = (wh & 0x0f) + 1;
              this.ctx.fillRect(baseX + sx, baseY + sy, sw, sh);
            }
            pos = sp;
          }

          this.q.consume(pos);
        }

        st.tx += 16;
      }
      st.tx = 0;
      st.ty += 16;
    }

    this.finishRect();
    return true;
  }
}

function rgbAt(q: ByteQueue, offset: number): string {
  const r = q.peekU8(offset);
  const g = q.peekU8(offset + 1);
  const b = q.peekU8(offset + 2);
  return `rgb(${r},${g},${b})`;
}

function ascii(bytes: Uint8Array): string {
  let out = "";
  for (let i = 0; i < bytes.length; i++) out += String.fromCharCode(bytes[i]);
  return out;
}

function encodeAscii(str: string): Uint8Array {
  const out = new Uint8Array(str.length);
  for (let i = 0; i < str.length; i++) out[i] = str.charCodeAt(i) & 0x7f;
  return out;
}

const KEY_MAP: Record<string, number> = {
  Backspace: 0xff08,
  Tab: 0xff09,
  Enter: 0xff0d,
  Escape: 0xff1b,
  Insert: 0xff63,
  Delete: 0xffff,
  Home: 0xff50,
  End: 0xff57,
  PageUp: 0xff55,
  PageDown: 0xff56,
  ArrowLeft: 0xff51,
  ArrowUp: 0xff52,
  ArrowRight: 0xff53,
  ArrowDown: 0xff54,
  F1: 0xffbe,
  F2: 0xffbf,
  F3: 0xffc0,
  F4: 0xffc1,
  F5: 0xffc2,
  F6: 0xffc3,
  F7: 0xffc4,
  F8: 0xffc5,
  F9: 0xffc6,
  F10: 0xffc7,
  F11: 0xffc8,
  F12: 0xffc9,
  Shift: 0xffe1,
  Control: 0xffe3,
  Alt: 0xffe9,
  Meta: 0xffeb,
  CapsLock: 0xffe5,
  ContextMenu: 0xff67,
  PrintScreen: 0xff61,
  ScrollLock: 0xff14,
  Pause: 0xff13,
};

const RIGHT_MODIFIERS: Record<string, number> = {
  ShiftRight: 0xffe2,
  ControlRight: 0xffe4,
  AltRight: 0xffea,
  MetaRight: 0xffec,
};

export function domKeyToKeysym(e: KeyboardEvent): number | null {
  if (e.code in RIGHT_MODIFIERS) return RIGHT_MODIFIERS[e.code];
  if (e.key in KEY_MAP) return KEY_MAP[e.key];
  if (e.key.length === 1) {
    const cp = e.key.codePointAt(0)!;
    if (cp >= 0x20 && cp <= 0x7e) return cp;
    if (cp >= 0xa0 && cp <= 0xff) return cp;
    return 0x01000000 | cp;
  }
  return null;
}
