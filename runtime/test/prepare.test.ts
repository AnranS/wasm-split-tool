import { describe, expect, it, vi } from 'vitest';

import { createPrepareClient } from '../src/prepare.js';

describe('createPrepareClient', () => {
  it('flushes once batch fills', async () => {
    const fetchSpy = vi.fn<typeof fetch>(
      async () => new Response(null, { status: 204 }),
    );
    const client = createPrepareClient({
      endpoint: 'http://x/report',
      flushBatchSize: 4,
      flushIntervalMs: 0,
      fetch: fetchSpy,
    });
    client.imports.report(1);
    client.imports.report(2);
    client.imports.report(3);
    expect(fetchSpy).not.toHaveBeenCalled();
    client.imports.report(4);
    await client.flush();
    expect(fetchSpy).toHaveBeenCalledTimes(1);
    const call = fetchSpy.mock.calls[0]!;
    const init = call[1]!;
    expect(init.method).toBe('POST');
    const body = init.body as Uint32Array;
    expect(Array.from(body)).toEqual([1, 2, 3, 4]);
  });

  it('flushes periodically and serializes POSTs', async () => {
    vi.useFakeTimers();
    const order: number[] = [];
    let nextId = 0;
    const fetchSpy = vi.fn<typeof fetch>(async (_url, init) => {
      const id = ++nextId;
      const body = init!.body as Uint32Array;
      order.push(...Array.from(body));
      return new Response(String(id));
    });
    const client = createPrepareClient({
      endpoint: 'http://x/report',
      flushIntervalMs: 100,
      fetch: fetchSpy,
    });

    client.imports.report(10);
    client.imports.report(11);
    await vi.advanceTimersByTimeAsync(150);
    expect(fetchSpy).toHaveBeenCalledTimes(1);

    client.imports.report(12);
    await vi.advanceTimersByTimeAsync(150);
    expect(fetchSpy).toHaveBeenCalledTimes(2);

    expect(order).toEqual([10, 11, 12]);
    vi.useRealTimers();
  });

  it('coerces sign-extended i32 to u32', async () => {
    const fetchSpy = vi.fn<typeof fetch>(async () => new Response(null));
    const client = createPrepareClient({
      flushBatchSize: 1,
      fetch: fetchSpy,
    });
    client.imports.report(-1);
    await client.flush();
    const init = fetchSpy.mock.calls[0]![1]!;
    const body = init.body as Uint32Array;
    expect(body[0]).toBe(0xffff_ffff);
  });

  it('uniqueCount tracks unique fids ignoring duplicates', async () => {
    const fetchSpy = vi.fn<typeof fetch>(async () => new Response(null));
    const client = createPrepareClient({
      flushIntervalMs: 0,
      flushBatchSize: 1_000_000,
      fetch: fetchSpy,
    });
    client.imports.report(1);
    client.imports.report(2);
    client.imports.report(2);
    client.imports.report(3);
    expect(client.uniqueCount()).toBe(3);
  });

  it('allocates bitmap memory only when bitmapPages > 0', () => {
    const a = createPrepareClient({ bitmapPages: 0 });
    expect(a.imports.bitmap).toBeUndefined();
    const b = createPrepareClient({ bitmapPages: 1 });
    expect(b.imports.bitmap).toBeInstanceOf(WebAssembly.Memory);
  });

  it('onFlushError fires when fetch rejects', async () => {
    const fetchSpy = vi.fn<typeof fetch>(async () => {
      throw new Error('boom');
    });
    const onFlushError = vi.fn();
    const client = createPrepareClient({
      flushBatchSize: 1,
      fetch: fetchSpy,
      onFlushError,
    });
    client.imports.report(7);
    await client.flush();
    expect(onFlushError).toHaveBeenCalledOnce();
    expect(onFlushError.mock.calls[0]![1]).toBe(1);
  });
});
