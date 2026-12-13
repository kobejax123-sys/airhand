import assert from "node:assert/strict";
import { test } from "node:test";
import { h264NeedsAvc } from "../src/lib/codec.ts";
import { VideoPlayer } from "../src/lib/video.ts";

test("decoder configure errors recover; late output is closed without drawing", () => {
  const previous = (globalThis as any).VideoDecoder;
  const chunks = (globalThis as any).EncodedVideoChunk;
  const decoders: any[] = [];
  let fail = true;
  let drawn = 0, closed = 0, unsupported = 0, keys = 0;
  (globalThis as any).VideoDecoder = class {
    state = "unconfigured";
    decodeQueueSize = 0;
    callbacks: any;
    constructor(callbacks: any) { this.callbacks = callbacks; decoders.push(this); }
    configure() { if (fail) throw new Error("unsupported config"); this.state = "configured"; }
    close() { this.state = "closed"; }
    decode() {}
  };
  (globalThis as any).EncodedVideoChunk = class { constructor(_: any) {} };
  const player = new VideoPlayer({
    canvas: { width: 16, height: 16 } as any,
    ctx: { drawImage() { drawn++; } } as any,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() { keys++; }, unsupported() { unsupported++; }, recovered() {}, resized() {},
  });
  const key = { seq: 1, key: true, codec: "av1" as const, width: 16, height: 16, captureUs: 0 };
  const data = new Uint8Array(1);
  try {
    assert.doesNotThrow(() => player.push(key, data));
    assert.equal(unsupported, 1);
    assert.equal(keys, 1);
    assert.equal(decoders[0].state, "closed");
    fail = false;
    player.push(key, data);
    player.reset();
    decoders[1].callbacks.output({ close() { closed++; } });
    assert.equal(closed, 1);
    assert.equal(drawn, 0);
  } finally {
    player.reset();
    (globalThis as any).VideoDecoder = previous;
    (globalThis as any).EncodedVideoChunk = chunks;
  }
});

test("画面增强：canvas 变成显示的大小、用最后一帧马上重画；增强不了时用浏览器缩放；报的是画面的大小", () => {
  const previous = (globalThis as any).VideoDecoder;
  const chunks = (globalThis as any).EncodedVideoChunk;
  const decoders: any[] = [];
  (globalThis as any).VideoDecoder = class {
    state = "unconfigured";
    decodeQueueSize = 0;
    callbacks: any;
    constructor(callbacks: any) { this.callbacks = callbacks; decoders.push(this); }
    configure() { this.state = "configured"; }
    close() { this.state = "closed"; }
    decode() {}
  };
  (globalThis as any).EncodedVideoChunk = class { constructor(_: any) {} };
  const canvas = { width: 16, height: 16 };
  const draws: any[][] = [];
  const ctx: any = { drawImage: (...args: any[]) => draws.push([...args, ctx.imageSmoothingQuality]) };
  const sizes: number[][] = [];
  const enhanced: any[][] = [];
  let enhanceWorks = true;
  const enhancedCanvas = { width: 0, height: 0 };
  const player = new VideoPlayer({
    canvas: canvas as any, ctx,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() {}, unsupported() {}, recovered() {},
    resized: (w, h) => sizes.push([w, h]),
    enhance: (frame, w, h, level) => {
      enhanced.push([frame.timestamp, w, h, level]);
      return enhanceWorks ? enhancedCanvas as any : null;
    },
  });
  const frame = (timestamp: number, w = 1280, h = 720) => ({
    timestamp, displayWidth: w, displayHeight: h, closed: false, close() { this.closed = true; },
  });
  try {
    player.push({ seq: 1, key: true, codec: "av1", width: 1280, height: 720, captureUs: 0 }, new Uint8Array(1));
    const output = (f: any) => decoders[0].callbacks.output(f);

    // 不增强：和以前一样按画面的大小画
    const a = frame(1);
    output(a);
    assert.deepEqual(sizes, [[1280, 720]]);
    assert.deepEqual([canvas.width, canvas.height], [1280, 720]);
    assert.deepEqual(draws.at(-1)!.slice(0, 3), [a, 0, 0]);
    assert.equal(a.closed, false, "最后一帧留着重画用");
    const b = frame(2);
    output(b);
    assert.equal(a.closed, true);
    assert.deepEqual(sizes, [[1280, 720]], "大小没变不再报");

    // 打开增强：没有新的帧也马上按显示的大小重画
    player.setLayout({ w: 1920, h: 1080 }, "medium");
    assert.deepEqual(enhanced, [[2, 1920, 1080, "medium"]]);
    assert.deepEqual([canvas.width, canvas.height], [1920, 1080]);
    assert.deepEqual(draws.at(-1)!.slice(0, 3), [enhancedCanvas, 0, 0]);
    assert.deepEqual(sizes, [[1280, 720]], "报的还是画面的大小，不是 canvas 的");
    const n = draws.length;
    player.setLayout({ w: 1920, h: 1080 }, "medium");
    assert.equal(draws.length, n, "没变不重画");

    // 新的帧也增强
    output(frame(3));
    assert.deepEqual(enhanced.at(-1), [3, 1920, 1080, "medium"]);

    // 增强不了（没有 WebGL2、出错）：用浏览器的高质量缩放画到显示的大小
    enhanceWorks = false;
    player.setLayout({ w: 2560, h: 1440 }, "high");
    assert.deepEqual([canvas.width, canvas.height], [2560, 1440]);
    assert.deepEqual(draws.at(-1)!.slice(1), [0, 0, 2560, 1440, "high"]);

    // 要缩小：同样走增强并输出显示的大小（增强不了时才回退浏览器缩放）
    enhanceWorks = true;
    const calls = enhanced.length;
    player.setLayout({ w: 1000, h: 600 }, "high");
    assert.equal(enhanced.length, calls + 1);
    assert.deepEqual(enhanced.at(-1), [3, 1000, 562, "high"]);
    assert.deepEqual([canvas.width, canvas.height], [1000, 562]);

    // 关掉：回到画面的大小
    player.setLayout(null, "off");
    assert.deepEqual([canvas.width, canvas.height], [1280, 720]);
    assert.deepEqual(draws.at(-1)!.length, 4);

    // 增强的结果画不上去（浏览器不支持）：这次和以后都用浏览器缩放，不再增强
    const drawImage = ctx.drawImage;
    ctx.drawImage = (...args: any[]) => {
      if (args[0] === enhancedCanvas) throw new Error("unsupported");
      return drawImage(...args);
    };
    player.setLayout({ w: 1920, h: 1080 }, "low");
    assert.deepEqual(draws.at(-1)!.slice(1, 5), [0, 0, 1920, 1080]);
    const tried = enhanced.length;
    player.setLayout({ w: 2560, h: 1440 }, "low");
    assert.equal(enhanced.length, tried);
    assert.deepEqual(draws.at(-1)!.slice(1, 5), [0, 0, 2560, 1440]);

    const last = frame(4);
    output(last);
    player.dispose();
    assert.equal(last.closed, true, "不要这个画面了：最后一帧也放掉");
  } finally {
    player.dispose();
    (globalThis as any).VideoDecoder = previous;
    (globalThis as any).EncodedVideoChunk = chunks;
  }
});

test("非 H.264 画面一直未解出首帧（缺关键帧或静止少帧）时超时自动降级，切回可用编码后不再误报", async () => {
  const previous = (globalThis as any).VideoDecoder;
  const chunks = (globalThis as any).EncodedVideoChunk;
  const decoders: any[] = [];
  (globalThis as any).VideoDecoder = class {
    state = "unconfigured";
    decodeQueueSize = 0;
    callbacks: any;
    constructor(callbacks: any) { this.callbacks = callbacks; decoders.push(this); }
    configure() { this.state = "configured"; }
    close() { this.state = "closed"; }
    decode() {}
  };
  (globalThis as any).EncodedVideoChunk = class { constructor(_: any) {} };
  const unsupported: string[] = [];
  const player = new VideoPlayer({
    canvas: { width: 16, height: 16 } as any,
    ctx: { drawImage() {} } as any,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() {},
    unsupported(c) { unsupported.push(c); },
    recovered() {},
    resized() {},
    decodeTimeoutMs: 25,
  });
  try {
    // 场景 1：只收到非关键帧（waitKey 一直拦截），也要能超时降级
    player.push({ seq: 1, key: false, codec: "av1", width: 1280, height: 720, captureUs: 0 }, new Uint8Array(1));
    await new Promise((r) => setTimeout(r, 45));
    assert.deepEqual(unsupported, ["av1"]);

    // 场景 2：仅收到 1 个关键帧（< 10 帧）但解码器迟迟不出帧，同样触发降级
    player.push({ seq: 2, key: true, codec: "av1", width: 1280, height: 720, captureUs: 0 }, new Uint8Array(1));
    await new Promise((r) => setTimeout(r, 45));
    assert.deepEqual(unsupported, ["av1", "av1"]);

    // 场景 3：切到 h265 后解出了 1 帧，不再触发降级
    player.push({ seq: 3, key: true, codec: "h265", width: 1280, height: 720, captureUs: 0 }, new Uint8Array(1));
    decoders.at(-1).callbacks.output({
      timestamp: 3000, displayWidth: 1280, displayHeight: 720, close() {},
    });
    await new Promise((r) => setTimeout(r, 45));
    assert.deepEqual(unsupported, ["av1", "av1"]);
  } finally {
    player.dispose();
    (globalThis as any).VideoDecoder = previous;
    (globalThis as any).EncodedVideoChunk = chunks;
  }
});

test("H.264 静止桌面超时先自动切 AVC 重试，再超时才上报不可解；首帧先画后通知 recovered", async () => {
  const previous = (globalThis as any).VideoDecoder;
  const chunks = (globalThis as any).EncodedVideoChunk;
  const decoders: any[] = [];
  let drawn = 0;
  const events: string[] = [];
  const recoveredInfos: any[] = [];
  const configs: any[] = [];
  (globalThis as any).VideoDecoder = class {
    state = "unconfigured";
    decodeQueueSize = 0;
    callbacks: any;
    constructor(callbacks: any) { this.callbacks = callbacks; decoders.push(this); }
    configure(cfg: any) { configs.push(cfg); this.state = "configured"; }
    close() { this.state = "closed"; }
    decode() {}
  };
  (globalThis as any).EncodedVideoChunk = class { constructor(_: any) {} };
  const unsupported: string[] = [];
  let keyRequests = 0;
  const player = new VideoPlayer({
    canvas: { width: 16, height: 16 } as any,
    ctx: { drawImage() { drawn++; events.push("draw"); } } as any,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() { keyRequests++; },
    unsupported(c) { unsupported.push(c); },
    recovered(info) { events.push("recovered"); recoveredInfos.push(info); },
    resized() {},
    decodeTimeoutMs: 25,
  });
  // SPS(0x67) + PPS(0x68) + IDR(0x65) 的 Annex-B 关键帧
  const annexBKey = new Uint8Array([
    0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x28,
    0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80,
    0, 0, 0, 1, 0x65, 0x88, 0x84,
  ]);
  try {
    assert.equal(h264NeedsAvc(), false);
    // 仅收到 1 个 H.264 Annex-B 关键帧、桌面静止且解码器不吐帧：应先切 AVC 并请求关键帧
    player.push({ seq: 1, key: true, codec: "h264", width: 1280, height: 720, captureUs: 0 }, annexBKey);
    assert.equal(configs.at(-1).description, undefined);
    await new Promise((r) => setTimeout(r, 45));
    assert.equal(h264NeedsAvc(), true);
    assert.deepEqual(unsupported, [], "第一次超时应静默切 AVC 重试，而不是立刻报错");
    assert.equal(keyRequests, 1);

    // 切 AVC 后再送 1 个关键帧仍不出帧：上报 h264 不可解
    player.push({ seq: 2, key: true, codec: "h264", width: 1280, height: 720, captureUs: 0 }, annexBKey);
    assert.ok(configs.at(-1).description instanceof Uint8Array, "已带上 avcC 描述");
    await new Promise((r) => setTimeout(r, 45));
    assert.deepEqual(unsupported, ["h264"]);

    // 后续关键帧解出第 1 帧时，先绘制画布再回调 recovered 并附带耗时与分辨率
    player.push({ seq: 3, key: true, codec: "h264", width: 1280, height: 720, captureUs: 0 }, annexBKey);
    decoders.at(-1).callbacks.output({
      timestamp: 3000, displayWidth: 1280, displayHeight: 720, close() {},
    });
    assert.equal(drawn, 1);
    assert.deepEqual(events, ["draw", "recovered"]);
    assert.equal(recoveredInfos[0].codec, "h264");
    assert.deepEqual([recoveredInfos[0].width, recoveredInfos[0].height], [1280, 720]);
    assert.equal(typeof recoveredInfos[0].decodeMs, "number");
  } finally {
    player.dispose();
    (globalThis as any).VideoDecoder = previous;
    (globalThis as any).EncodedVideoChunk = chunks;
  }
});

test("积压时复用现成的关键帧、跳过过时绘制，音画同步和断线清理不丢最后一帧", async () => {
  const saved = [globalThis.VideoDecoder, globalThis.EncodedVideoChunk];
  const decoders: any[] = [];
  const drawn: number[] = [], closed: number[] = [];
  let keys = 0;
  (globalThis as any).VideoDecoder = class {
    decodeQueueSize = 0;
    state = "configured";
    output: any;
    submitted: number[] = [];
    constructor({ output }: any) { this.output = output; decoders.push(this); }
    configure() {}
    close() { this.state = "closed"; }
    decode(c: any) { this.submitted.push(c.timestamp); }
  };
  (globalThis as any).EncodedVideoChunk = class { constructor(c: any) { Object.assign(this, c); } };
  const sync = { enabled: false, onVideo: (_: number, now: number) => now };
  const player = new VideoPlayer({
    canvas: { width: 16, height: 16 } as any,
    ctx: { drawImage(f: any) { drawn.push(f.timestamp); } } as any,
    sync: sync as any,
    requestKeyframe() { keys++; }, unsupported() { assert.fail(); }, recovered() {}, resized() {},
  });
  const push = (seq: number, key: boolean, fps = 60) => player.push({
    seq, key, codec: "av1", width: 16, height: 16, captureUs: seq * 1e6 / fps,
  }, new Uint8Array(1));
  const output = (n: number) => decoders.at(-1).output({
    timestamp: n * 1000, displayWidth: 16, displayHeight: 16, close() { closed.push(n); },
  });
  try {
    for (const fps of [30, 60, 90, 120]) {
      player.reset();
      push(1, true, fps);
      const old = decoders.at(-1);
      old.decodeQueueSize = 9;
      push(2, true, fps);
      push(3, false, fps);
      assert.equal(old.state, "closed");
      assert.deepEqual(decoders.at(-1).submitted, [2000, 3000]);
      assert.equal(keys, 0);
    }
    const d = decoders.at(-1);
    output(2);
    d.decodeQueueSize = 3;
    output(3);
    push(4, false);
    output(4);
    await new Promise((r) => setTimeout(r, 20));
    assert.deepEqual(drawn, [2000, 4000]);
    assert.ok(closed.includes(3));
    const stats = player.stats();
    assert.ok(stats.drawFps > 0 && stats.recoveryMs !== null);
    assert.equal(stats.skippedDraws, 1);
    assert.equal(stats.queueDepth, 3);
    sync.enabled = true;
    push(5, false);
    output(5);
    assert.equal(drawn.at(-1), 5000);
    push(6, false);
    await new Promise((r) => setTimeout(r, 130));
    push(7, false);
    assert.equal(keys, 1, "队列只有三帧，但已超过时间预算");
    assert.equal(d.state, "closed");
    player.reset();
    assert.equal(player.stats().skippedDraws, 0);
    push(8, true);
    decoders.at(-1).decodeQueueSize = 9;
    sync.onVideo = (_, now) => now + 500;
    push(9, false);
    push(10, true);
    push(11, false);
    player.flush();
    assert.deepEqual(decoders.at(-1).submitted, [10000, 11000]);
    assert.equal(keys, 1, "同步队列中已有关键帧，不重复请求");
  } finally {
    player.dispose();
    [globalThis.VideoDecoder, globalThis.EncodedVideoChunk] = saved as [typeof VideoDecoder, typeof EncodedVideoChunk];
  }
});
