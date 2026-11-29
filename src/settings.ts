export type OverlaySettings = {
  encoder: string
  preset: string
  crf: string
  bpp: string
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
  return args
}
