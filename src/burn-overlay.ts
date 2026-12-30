import { existsSync } from 'node:fs'
import { readdir, rm } from 'node:fs/promises'
import path from 'node:path'
import { Logger } from 'tslog';
import { run } from './utils.ts';
import { hasBurnedOverlay, markBurned } from './file-attributes.ts';

export { hasBurnedOverlay } from './file-attributes.ts';

const log = new Logger({ name: 'burn-overlay' });

const OVERLAY_DIR = path.join(import.meta.dirname, 'rust-overlay')
const RUST_OVERLAY =
  process.env.RUST_OVERLAY ?? path.join(OVERLAY_DIR, 'target', 'release', 'video-date-overlay')

export type OverlayOptions = {
  /** Keep only the `[start, end)` window (seconds) of the input. */
  start?: number
  end?: number
  /** Draw the date overlay (default true). False preserves already-burned pixels. */
  overlay?: boolean
  /** Destination path (must be .mp4). Defaults to replacing `filePath` in place. */
  outputPath?: string
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

/** Remove the Rust binary's `<stem>.<pid>.partial.<ext> temp file after a kill. */
async function removeOverlayPartials(filePath: string): Promise<void> {
  const { dir, name, ext } = path.parse(filePath)
  const extension = ext.replace(/^\./, '')
  if (!extension) return

  const pattern = new RegExp(
    `^\\.${escapeRegExp(name)}\\.\\d+\\.partial\\.${escapeRegExp(extension)}$`,
  )

  try {
    const entries = await readdir(dir)
    await Promise.all(
      entries
        .filter((entry) => pattern.test(entry))
        .map((entry) => rm(path.join(dir, entry), { force: true }).catch(() => {})),
    )
  } catch {
    // The directory may be gone already; nothing left to clean up.
  }
}

/** Trim (optionally), convert container, and burn the date overlay in one encode pass. */
export async function burnOverlay(
  filePath: string,
  signal?: AbortSignal,
  options: OverlayOptions = {},
): Promise<string> {
  const outputPath = options.outputPath ?? filePath
  const inPlace = path.resolve(outputPath) === path.resolve(filePath)
  if (!outputPath.toLowerCase().endsWith('.mp4')) {
    throw new Error(`Overlay output must be .mp4: ${outputPath}`)
  }

  if (!existsSync(RUST_OVERLAY)) {
    throw new Error(
      `missing ${RUST_OVERLAY}; build it with "cargo build --release" in ${OVERLAY_DIR}`,
    )
  }

  const args = ['--quiet']
  if (options.start !== undefined) args.push('--start', String(options.start))
  if (options.end !== undefined) args.push('--end', String(options.end))
  if (options.overlay === false) args.push('--no-overlay')
  if (inPlace) args.push('--in-place')
  else args.push('-y')
  args.push(filePath)
  if (!inPlace) args.push(outputPath)

  log.info('video-date-overlay start', {
    filePath,
    outputPath,
    start: options.start,
    end: options.end,
    overlay: options.overlay !== false,
  })

  try {
    await run(RUST_OVERLAY, args, signal)
    await markBurned(outputPath)
    return outputPath
  } catch (error) {
    // A killed Rust process cannot run its own cleanup, so remove its temp file.
    await removeOverlayPartials(outputPath)
    if (!inPlace) await removeOverlayPartials(filePath)
    throw error
  }
}
