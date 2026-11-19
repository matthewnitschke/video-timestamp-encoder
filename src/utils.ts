import { execFile } from 'node:child_process';
import { access, constants, stat } from 'node:fs/promises'
import { promisify } from 'node:util';

const execFileAsync = promisify(execFile)

export async function pathExists(target: string): Promise<boolean> {
 try {
    await access(target, constants.F_OK);
    return true;
  } catch {
    return false;
  }
}


export async function run(command: string, args: string[]): Promise<string> {
  const { stdout } = await execFileAsync(command, args, { maxBuffer: 32 * 1024 * 1024 })
  return stdout
}
