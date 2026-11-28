type QueueEntry<T> = {
  item: T
  resolve: () => void
  reject: (reason: unknown) => void
}

type ActiveItem<T> = {
  item: T
  startedAt: Temporal.Instant
}

/**
 * FIFO queue with a single long-lived worker: the first item added is the
 * first one processed. The worker stays alive for the lifetime of the queue
 * and parks on a promise signal when there is no work, so it neither polls
 * nor blocks Node's event loop.
 */
export class ProcessQueue<T> {
  private readonly queue: QueueEntry<T>[] = []
  private readonly idleWaiters: Array<() => void> = []
  private wake: (() => void) | undefined
  private active: ActiveItem<T> | undefined
  private stopped = false

  readonly errors: unknown[] = []

  private readonly process: (item: T) => Promise<void>

  constructor(process: (item: T) => Promise<void>) {
    this.process = process
    void this.worker()
  }

  get size(): number {
    return this.queue.length
  }

  get processing(): boolean {
    return this.active !== undefined
  }

  /** The item currently being processed, if any. */
  get currentItem(): T | undefined {
    return this.active?.item
  }

  /** When the current item started processing, if any. */
  get startedAt(): Temporal.Instant | undefined {
    return this.active?.startedAt
  }

  /** How long the current item has been processing, if any. */
  get runtime(): Temporal.Duration | undefined {
    const startedAt = this.active?.startedAt
    return startedAt ? Temporal.Now.instant().since(startedAt) : undefined
  }

  /** Alias for runtime. */
  get currentRuntime(): Temporal.Duration | undefined {
    return this.runtime
  }

  /**
   * Enqueues an item and returns immediately. The returned promise settles
   * when this item has been processed, but it does not need to be awaited.
   */
  add(...items: T[]): Promise<void> {
    if (this.stopped) {
      const rejected = Promise.reject(new Error('ProcessQueue is stopped'))
      void rejected.catch(() => {})
      return rejected
    }

    let promises: Promise<void>[] = []

    for (let item of items) {
      let resolve!: () => void
      let reject!: (reason: unknown) => void
  
      const completed = new Promise<void>((res, rej) => {
        resolve = res
        reject = rej
      })
  
      // Mark the promise handled so fire-and-forget callers don't produce an
      // unhandled rejection; awaiting callers still receive the error.
      void completed.catch(() => {})
  
      this.queue.push({ item, resolve, reject })
      promises.push(completed);
    }

    this.wakeWorker()

    // Fire-and-forget callers don't have to catch this aggregate, but callers
    // that do await it still see the error.
    const completed = Promise.all(promises) as unknown as Promise<void>
    void completed.catch(() => {})
    return completed
  }

  /**
   * Resolves once the queue has drained. Returns immediately if idle.
   */
  onIdle(): Promise<void> {
    if (!this.active && this.queue.length === 0) {
      return Promise.resolve()
    }

    return new Promise<void>((resolve) => {
      this.idleWaiters.push(resolve)
    })
  }

  /** Stops the worker and rejects anything still waiting in the queue. */
  stop(): void {
    if (this.stopped) return

    this.stopped = true

    for (const entry of this.queue.splice(0)) {
      const error = new Error('ProcessQueue was stopped before this item was processed')
      this.errors.push(error)
      entry.reject(error)
    }

    this.flushIdleWaiters()
    this.wakeWorker()
  }

  private async worker(): Promise<void> {
    while (!this.stopped) {
      const entry = this.queue.shift()

      if (!entry) {
        await this.waitForWork()
        continue
      }

      this.active = {
        item: entry.item,
        startedAt: Temporal.Now.instant(),
      }

      try {
        await this.process(entry.item)
        entry.resolve()
      } catch (error) {
        this.errors.push(error)
        entry.reject(error)
      } finally {
        this.active = undefined
      }

      if (this.queue.length === 0) this.flushIdleWaiters()
    }

    this.flushIdleWaiters()
  }

  private waitForWork(): Promise<void> {
    return new Promise<void>((resolve) => {
      this.wake = resolve
    })
  }

  private wakeWorker(): void {
    const wake = this.wake
    this.wake = undefined
    wake?.()
  }

  private flushIdleWaiters(): void {
    const waiters = this.idleWaiters.splice(0)
    for (const resolve of waiters) resolve()
  }
}
