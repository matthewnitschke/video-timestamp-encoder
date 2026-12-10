import { execFile } from 'node:child_process';
import { access, constants, stat } from 'node:fs/promises'
import { promisify } from 'node:util';
import { Logger } from 'tslog';

const execFileAsync = promisify(execFile)
const log = new Logger({ name: 'run' });

export async function asyncFilter<T>(
  items: readonly T[],
  predicate: (item: T, index: number, items: readonly T[]) => boolean | Promise<boolean>,
  thisArg?: unknown,
): Promise<T[]> {
  const result: T[] = []

  for (let index = 0; index < items.length; index++) {
    // Match Array.prototype.filter by skipping holes in sparse arrays.
    if (!(index in items)) continue

    const item = items[index]!
    if (await predicate.call(thisArg, item, index, items)) {
      result.push(item)
    }
  }

  return result
}

// Importing this module installs Array.prototype.asyncFilter.
declare global {
  interface Array<T> {
    asyncFilter(
      predicate: (item: T, index: number, items: T[]) => boolean | Promise<boolean>,
      thisArg?: unknown,
    ): Promise<T[]>
  }

  interface ReadonlyArray<T> {
    asyncFilter(
      predicate: (item: T, index: number, items: readonly T[]) => boolean | Promise<boolean>,
      thisArg?: unknown,
    ): Promise<T[]>
  }
}

if (!Array.prototype.asyncFilter) {
  Object.defineProperty(Array.prototype, 'asyncFilter', {
    configurable: true,
    writable: true,
    enumerable: false,
    value: function <T>(
      this: readonly T[],
      predicate: (item: T, index: number, items: readonly T[]) => boolean | Promise<boolean>,
      thisArg?: unknown,
    ): Promise<T[]> {
      return asyncFilter(this, predicate, thisArg)
    },
  })
}

export async function pathExists(target: string): Promise<boolean> {
 try {
    await access(target, constants.F_OK);
    return true;
  } catch {
    return false;
  }
}


export async function run(
  command: string,
  args: string[],
  signal?: AbortSignal,
): Promise<string> {
  const startedAt = Date.now()
  log.info('exec start', { command, args })
  try {
    const { stdout, stderr } = await execFileAsync(command, args, {
      maxBuffer: 32 * 1024 * 1024,
      signal,
    })

    const durationMs = Date.now() - startedAt
    if (stderr?.trim()) {
      log.warn('exec stderr', { command, durationMs, stderr: stderr.trim().slice(0, 4000) })
    }
    log.info('exec done', { command, durationMs, stdoutBytes: stdout?.length ?? 0 })

    return stdout
  } catch (error) {
    const durationMs = Date.now() - startedAt
    const err = error as NodeJS.ErrnoException & { stdout?: string; stderr?: string; code?: unknown; signal?: unknown }
    log.error('exec failed', {
      command,
      args,
      durationMs,
      message: err.message,
      code: err.code,
      signal: err.signal,
      stdout: err.stdout?.trim().slice(0, 4000),
      stderr: err.stderr?.trim().slice(0, 4000),
    })
    throw error
  }
}
