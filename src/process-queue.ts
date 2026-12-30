type QueueEntry<T> = {
  item: T
  resolve: () => void
  reject: (reason: unknown) => void
}

type ActiveItem<T> = {
  item: T
  startedAt: Temporal.Instant
  controller: AbortController
}

type ProcessFunction<T> = (item: T, signal: AbortSignal) => Promise<void>

function isAbortError(error: unknown): boolean {
  return error instanceof Error && error.name === 'AbortError'
}

/**
 * FIFO queue with a configurable number of long-lived workers: the first item
 * added is the first one picked up. Workers stay alive for the lifetime of the
 * queue and park on a promise signal when there is no work, so they neither
 * poll nor block Node's event loop.
 */
export class ProcessQueue<T> {
  private readonly queue: QueueEntry<T>[] = []
  private readonly idleWaiters: Array<() => void> = []
  private readonly wakeWaiters: Array<() => void> = []
  private readonly active: ActiveItem<T>[] = []
  private stopped = false
  private workers = 0
  private targetConcurrency: number
  private totalAdded = 0
  private completed = 0

  readonly errors: unknown[] = []

  private readonly process: ProcessFunction<T>

  constructor(process: ProcessFunction<T>, concurrency = 1) {
    if (!Number.isInteger(concurrency) || concurrency < 1) {
      throw new Error('concurrency must be a positive integer')
    }
    this.process = process
    this.targetConcurrency = concurrency
    for (let i = 0; i < concurrency; i++) void this.worker()
  }

  get size(): number {
    return this.queue.length
  }

  /** Items waiting in the FIFO queue (not yet picked up by a worker). */
  get queuedItems(): T[] {
    return this.queue.map((entry) => entry.item)
  }

  get processing(): boolean {
    return this.active.length > 0
  }

  /** The first item currently being processed, if any. */
  get currentItem(): T | undefined {
    return this.active[0]?.item
  }

  /** When the first active item started processing, if any. */
  get startedAt(): Temporal.Instant | undefined {
    return this.active[0]?.startedAt
  }

  /** How long the first active item has been processing, if any. */
  get runtime(): Temporal.Duration | undefined {
    const startedAt = this.active[0]?.startedAt
    return startedAt ? Temporal.Now.instant().since(startedAt) : undefined
  }

  /** Alias for runtime. */
  get currentRuntime(): Temporal.Duration | undefined {
    return this.runtime
  }

  /** All items currently being processed with their start times, in insertion order. */
  get activeItems(): ReadonlyArray<{ item: T; startedAt: Temporal.Instant }> {
    return this.active.map((a) => ({ item: a.item, startedAt: a.startedAt }))
  }

  /** The desired number of concurrent workers. */
  get concurrency(): number {
    return this.targetConcurrency
  }

  /** Number of workers currently running, including those finishing in-flight work. */
  get workerCount(): number {
    return this.workers
  }

  /** Progress percentage (0-100) based on completed items vs total added. Returns 0 when idle. */
  get progress(): number {
    if (this.totalAdded === 0) return 0
    return Math.round((this.completed / this.totalAdded) * 100)
  }

  /**
   * Changes the desired worker count. Scaling up spawns workers immediately;
   * scaling down lets in-flight jobs finish and retires excess workers when
   * they would otherwise pick up more work.
   */
  setConcurrency(concurrency: number): void {
    if (!Number.isInteger(concurrency) || concurrency < 1) {
      throw new Error('concurrency must be a positive integer')
    }

    this.targetConcurrency = concurrency

    if (this.stopped) return

    if (this.workers < concurrency) {
      for (let i = this.workers; i < concurrency; i++) void this.worker()
    } else if (this.workers > concurrency) {
      this.wakeWorkers()
    }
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
      promises.push(completed)
    }

    this.totalAdded += items.length
    this.wakeWorkers()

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
    if (this.active.length === 0 && this.queue.length === 0) {
      return Promise.resolve()
    }

    return new Promise<void>((resolve) => {
      this.idleWaiters.push(resolve)
    })
  }

  /**
   * Aborts active work and drops queued items. The queue stays usable so the
   * caller can start a fresh batch afterwards.
   */
  cancel(): void {
    this.abortActive()

    for (const entry of this.queue.splice(0)) {
      entry.reject(new Error('ProcessQueue was cancelled'))
    }

    this.flushIdleWaiters()
  }

  /** Stops the workers and rejects anything still waiting in the queue. */
  stop(): void {
    if (this.stopped) return

    this.stopped = true
    this.abortActive()

    for (const entry of this.queue.splice(0)) {
      const error = new Error('ProcessQueue was stopped before this item was processed')
      this.errors.push(error)
      entry.reject(error)
    }

    this.flushIdleWaiters()
    this.wakeWorkers()
  }

  private async worker(): Promise<void> {
    this.workers++

    try {
      while (!this.stopped) {
        if (this.workers > this.targetConcurrency) return

        const entry = this.queue.shift()

        if (!entry) {
          await this.waitForWork()
          continue
        }

        const controller = new AbortController()
        const active: ActiveItem<T> = {
          item: entry.item,
          startedAt: Temporal.Now.instant(),
          controller,
        }
        this.active.push(active)

        try {
          await this.process(entry.item, controller.signal)
          entry.resolve()
        } catch (error) {
          if (!isAbortError(error)) this.errors.push(error)
          entry.reject(error)
        } finally {
          this.completed++
          const index = this.active.indexOf(active)
          if (index !== -1) this.active.splice(index, 1)
        }

        if (this.queue.length === 0 && this.active.length === 0) this.flushIdleWaiters()
      }
    } finally {
      this.workers--
      if (!this.stopped && this.workers < this.targetConcurrency) {
        for (let i = this.workers; i < this.targetConcurrency; i++) void this.worker()
      }
      this.wakeWorkers()
      this.flushIdleWaiters()
    }
  }

  private abortActive(): void {
    for (const active of this.active) active.controller.abort()
  }

  private waitForWork(): Promise<void> {
    return new Promise<void>((resolve) => {
      this.wakeWaiters.push(resolve)
    })
  }

  private wakeWorkers(): void {
    const waiters = this.wakeWaiters.splice(0)
    for (const wake of waiters) wake()
  }

  private flushIdleWaiters(): void {
    if (this.active.length === 0 && this.queue.length === 0) {
      this.totalAdded = 0
      this.completed = 0
      const waiters = this.idleWaiters.splice(0)
      for (const resolve of waiters) resolve()
    }
  }
}
