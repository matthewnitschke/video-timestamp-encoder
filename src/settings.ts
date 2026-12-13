export type OverlaySettings = {
  encoder: string
  preset: string
  crf: string
  bpp: string
  width: string
  height: string
  fps: string
  audioRate: string
}

export type AppSettings = OverlaySettings & {
  parallelJobs: number
}

function parseParallelJobs(value: unknown, fallback: number): number {
  const parsed = typeof value === 'number' ? value : Number(value)
  if (Number.isInteger(parsed) && parsed >= 1) return parsed
  return fallback
}

function stringSetting(value: unknown, fallback: string): string {
  if (value === undefined || value === null) return fallback
  return String(value).trim()
}

const settings: AppSettings = {
  encoder: process.env.OVERLAY_ENCODER ?? '',
  preset: process.env.OVERLAY_PRESET ?? '',
  crf: process.env.OVERLAY_CRF ?? '',
  bpp: process.env.OVERLAY_BPP ?? '',
  // Every clip is normalized to one format while the date is burned in, so
  // video-concat can join a whole year by stream copy instead of re-encoding.
  width: process.env.OVERLAY_WIDTH ?? '1920',
  height: process.env.OVERLAY_HEIGHT ?? '1080',
  fps: process.env.OVERLAY_FPS ?? '30000/1001',
  audioRate: process.env.OVERLAY_AUDIO_RATE ?? '48000',
  parallelJobs: parseParallelJobs(process.env.PARALLEL_JOBS, 1),
}

export function getSettings(): AppSettings {
  return { ...settings }
}

export function updateSettings(patch: Partial<Record<keyof AppSettings, unknown>>): AppSettings {
  if ('encoder' in patch) settings.encoder = stringSetting(patch.encoder, settings.encoder)
  if ('preset' in patch) settings.preset = stringSetting(patch.preset, settings.preset)
  if ('crf' in patch) settings.crf = stringSetting(patch.crf, settings.crf)
  if ('bpp' in patch) settings.bpp = stringSetting(patch.bpp, settings.bpp)
  if ('width' in patch) settings.width = stringSetting(patch.width, settings.width)
  if ('height' in patch) settings.height = stringSetting(patch.height, settings.height)
  if ('fps' in patch) settings.fps = stringSetting(patch.fps, settings.fps)
  if ('audioRate' in patch) settings.audioRate = stringSetting(patch.audioRate, settings.audioRate)
  if ('parallelJobs' in patch) settings.parallelJobs = parseParallelJobs(patch.parallelJobs, settings.parallelJobs)

  return getSettings()
}

export function overlayArgs(): string[] {
  const args: string[] = []
  const add = (name: string, value: string) => {
    if (value !== '') args.push(name, value)
  }

  add('--encoder', settings.encoder)
  add('--preset', settings.preset)
  add('--crf', settings.crf)
  add('--bpp', settings.bpp)
  add('--width', settings.width)
  add('--height', settings.height)
  add('--fps', settings.fps)
  add('--audio-rate', settings.audioRate)
  return args
}
