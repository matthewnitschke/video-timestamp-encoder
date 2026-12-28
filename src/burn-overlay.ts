import { existsSync } from 'node:fs'
import { readdir, rm } from 'node:fs/promises'
import path from 'node:path'
import { Logger } from 'tslog';
import { run } from './utils.ts';
import { hasBurnedOverlay, setCachedTags } from './file-attributes.ts';

export { hasBurnedOverlay } from './file-attributes.ts';

const log = new Logger({ name: 'burn-overlay' });

const OVERLAY_DIR = path.join(import.meta.dirname, 'rust-overlay')
const RUST_OVERLAY =
  process.env.RUST_OVERLAY ?? path.join(OVERLAY_DIR, 'target', 'release', 'video-date-overlay')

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

export async function burnOverlay(filePath: string, signal?: AbortSignal): Promise<void> {
  log.info('burn overlay', filePath)
  if (!filePath.toLowerCase().endsWith('.mp4')) return;

  const file = path.basename(filePath);

  if (await hasBurnedOverlay(filePath)) {
    log.info(`already burned, skipping`, filePath)
    return
  }

  if (!existsSync(RUST_OVERLAY)) {
    throw new Error(
      `missing ${RUST_OVERLAY}; build it with "cargo build --release" in ${OVERLAY_DIR}`,
    )
  }

  log.info('Burning overlay', filePath)

  try {
    await run(RUST_OVERLAY, ['--in-place', '--quiet', filePath], signal)
    // The Rust overlay tags burned=1; share that result without another probe.
    setCachedTags(filePath, { burned: '1' })
  } catch (error) {
    // A killed Rust process cannot run its own cleanup, so remove its temp file.
    await removeOverlayPartials(filePath)
    throw error
  }

  log.info(`Burned overlay: ${file}`)
}
