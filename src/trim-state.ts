import { readFile, rename, writeFile } from 'node:fs/promises'
import path from 'node:path'

/** Per-folder JSON state. Keys are file paths relative to the folder (as used by /trim-files). */
export type TrimFileState = {
  deleted?: boolean
  /** Up to two playback timestamps (seconds), in ascending order: start and end of the kept range. */
  trimPoints?: number[]
}

export type TrimState = {
  version: number
  files: Record<string, TrimFileState>
}

export const TRIM_STATE_FILENAME = '.trim-state.json'

// Bumped on every persisted trim-state write so caches (folder summaries, SSE
// status) can react immediately without waiting for fs.watch debounce.
let trimStateRevision = 0
export function getTrimStateRevision(): number {
  return trimStateRevision
}

function statePath(folderDir: string): string {
  return path.join(folderDir, TRIM_STATE_FILENAME)
}

function emptyState(): TrimState {
  return { version: 1, files: {} }
}

function parseTrimPoints(value: unknown): number[] | undefined {
  if (!Array.isArray(value)) return undefined
  const points = value
    .filter((point): point is number => typeof point === 'number' && Number.isFinite(point) && point >= 0)
    .sort((a, b) => a - b)
    .slice(0, 2)
  return points.length ? points : undefined
}

function parseState(raw: string): TrimState {
  try {
    const parsed: unknown = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return emptyState()
    const rawFiles = (parsed as { files?: unknown }).files
    const files: Record<string, TrimFileState> = {}
    if (rawFiles && typeof rawFiles === 'object' && !Array.isArray(rawFiles)) {
      for (const [file, value] of Object.entries(rawFiles)) {
        if (value && typeof value === 'object' && !Array.isArray(value)) {
          const entry: TrimFileState = {
            deleted: (value as { deleted?: unknown }).deleted === true,
          }
          const trimPoints = parseTrimPoints((value as { trimPoints?: unknown }).trimPoints)
          if (trimPoints) entry.trimPoints = trimPoints
          files[file] = entry
        }
      }
    }
    return { version: 1, files }
  } catch {
    return emptyState()
  }
}

// Serialize writes per folder so concurrent marks never overwrite each other.
const writeChains = new Map<string, Promise<unknown>>()

function withFolderLock<T>(folderDir: string, fn: () => Promise<T>): Promise<T> {
  const previous = writeChains.get(folderDir) ?? Promise.resolve()
  const next = previous.then(fn, fn)
  writeChains.set(folderDir, next.finally(() => {
    if (writeChains.get(folderDir) === next) writeChains.delete(folderDir)
  }))
  return next
}

export async function readTrimState(folderDir: string): Promise<TrimState> {
  try {
    return parseState(await readFile(statePath(folderDir), 'utf8'))
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return emptyState()
    throw error
  }
}

export async function updateTrimFile(
  folderDir: string,
  file: string,
  patch: TrimFileState,
): Promise<TrimState> {
  return withFolderLock(folderDir, async () => {
    const state = await readTrimState(folderDir)
    const next: TrimFileState = { ...state.files[file], ...patch }
    if (patch.trimPoints && patch.trimPoints.length === 0) delete next.trimPoints
    if (next.deleted || Object.keys(next).some((key) => key !== 'deleted')) {
      state.files[file] = next
    } else {
      delete state.files[file]
    }

    const target = statePath(folderDir)
    const temp = `${target}.${process.pid}.${Date.now()}.tmp`
    await writeFile(temp, JSON.stringify(state, null, 2) + '\n', 'utf8')
    await rename(temp, target)
    trimStateRevision++
    return state
  })
}
