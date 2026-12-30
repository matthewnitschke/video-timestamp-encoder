import { open } from 'node:fs/promises'
import { run } from './utils.ts'
import { fingerprint } from './file-attributes.ts'

const FFPROBE = process.env.FFPROBE ?? 'ffprobe'
const CACHE_LIMIT = 4096
/** Upper bound on how many bytes of a `moov` box we read to find `mvhd`. */
const MAX_MOOV_READ = 1024 * 1024

type DurationCacheEntry = { fingerprint: string; seconds: number }
const cache = new Map<string, DurationCacheEntry>()
const inFlight = new Map<string, Promise<number | null>>()

/** Bumped whenever a new duration is cached, so summaries refresh. */
let durationCacheRevision = 0
export function getDurationRevision(): number {
  return durationCacheRevision
}

type BoxHeader = { type: string; size: number; headerSize: number } | null

function readBoxHeader(buf: Buffer, offset: number, available: number): BoxHeader {
  if (offset + 8 > available) return null
  let size = buf.readUInt32BE(offset)
  const type = buf.toString('ascii', offset + 4, offset + 8)
  let headerSize = 8
  if (size === 1) {
    if (offset + 16 > available) return null
    size = Number(buf.readBigUInt64BE(offset + 8))
    headerSize = 16
  } else if (size === 0) {
    // Box extends to the end of its parent container / file.
    size = Number.POSITIVE_INFINITY
  }
  if (size !== Number.POSITIVE_INFINITY && size < headerSize) return null
  return { type, size, headerSize }
}

function parseMvhd(buf: Buffer, boxOffset: number, boxSize: number): number | null {
  if (boxOffset + 12 > buf.length || boxSize < 28) return null
  const version = buf[boxOffset + 8]!
  if (version === 1) {
    if (boxSize < 40 || boxOffset + 40 > buf.length) return null
    const timescale = buf.readUInt32BE(boxOffset + 28)
    const duration = Number(buf.readBigUInt64BE(boxOffset + 32))
    if (timescale <= 0 || !Number.isFinite(duration)) return null
    const seconds = duration / timescale
    return Number.isFinite(seconds) && seconds >= 0 ? seconds : null
  }
  const timescale = buf.readUInt32BE(boxOffset + 20)
  const duration = buf.readUInt32BE(boxOffset + 24)
  if (timescale <= 0) return null
  const seconds = duration / timescale
  return Number.isFinite(seconds) && seconds >= 0 ? seconds : null
}

/**
 * Read duration directly from the `moov` -> `mvhd` atom (ISO BMFF / QuickTime),
 * touching only a few KB of the file and spawning no child processes. `moov` is
 * at the end of typical iPhone .mov files, so walk top-level atoms to find it.
 */
async function readMvhdDurationSeconds(filePath: string): Promise<number | null> {
  let handle
  try {
    handle = await open(filePath, 'r')
    const { size: fileSize } = await handle.stat()
    const header = Buffer.alloc(16)
    let pos = 0

    while (pos + 8 <= fileSize) {
      const { bytesRead } = await handle.read(header, 0, 16, pos)
      if (bytesRead < 8) break
      const box = readBoxHeader(header, 0, bytesRead)
      if (!box) break

      const boxSize = box.size === Number.POSITIVE_INFINITY ? fileSize - pos : box.size
      if (box.type === 'moov') {
        const contentSize = Math.max(0, boxSize - box.headerSize)
        const readSize = Math.min(contentSize, MAX_MOOV_READ)
        if (readSize < 8) return null
        const moov = Buffer.alloc(readSize)
        const { bytesRead: moovRead } = await handle.read(moov, 0, readSize, pos + box.headerSize)
        let childPos = 0
        while (childPos + 8 <= moovRead) {
          const child = readBoxHeader(moov, childPos, moovRead)
          if (!child) break
          const childSize =
            child.size === Number.POSITIVE_INFINITY ? moovRead - childPos : child.size
          if (child.type === 'mvhd') return parseMvhd(moov, childPos, childSize)
          if (childSize <= 0) break
          childPos += childSize
        }
        return null
      }

      if (boxSize <= 0) break
      pos += boxSize
    }
    return null
  } catch {
    return null
  } finally {
    await handle?.close().catch(() => {})
  }
}

async function probeDurationSeconds(filePath: string, signal?: AbortSignal): Promise<number | null> {
  try {
    const out = await run(
      FFPROBE,
      [
        '-v',
        'error',
        '-show_entries',
        'format=duration',
        '-of',
        'default=noprint_wrappers=1:nokey=1',
        filePath,
      ],
      signal,
    )
    const seconds = Number.parseFloat(out.trim())
    return Number.isFinite(seconds) && seconds >= 0 ? seconds : null
  } catch {
    return null
  }
}

/**
 * Clip duration in seconds, cached per file fingerprint. For MP4/MOV-family
 * containers this reads only the `mvhd` atom (no `ffprobe` process); other
 * formats (or missing `mvhd`) fall back to a cached `ffprobe` lookup.
 */
export async function getVideoDurationSeconds(
  filePath: string,
  signal?: AbortSignal,
): Promise<number | null> {
  const key = await fingerprint(filePath)
  if (key === undefined) return null

  const existing = cache.get(filePath)
  if (existing?.fingerprint === key) return existing.seconds

  const pendingExisting = inFlight.get(filePath)
  if (pendingExisting) return pendingExisting

  const pending = (async () => {
    const fromHeader = await readMvhdDurationSeconds(filePath)
    const seconds = fromHeader ?? (await probeDurationSeconds(filePath, signal))
    if (seconds !== null) {
      const nowKey = await fingerprint(filePath)
      if (nowKey === key) {
        cache.set(filePath, { fingerprint: key, seconds })
        durationCacheRevision++
        while (cache.size > CACHE_LIMIT) {
          const oldest = cache.keys().next().value
          if (oldest === undefined) break
          cache.delete(oldest)
        }
      }
    }
    return seconds
  })()

  inFlight.set(filePath, pending)
  try {
    return await pending
  } finally {
    inFlight.delete(filePath)
  }
}
