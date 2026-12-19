import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';

export interface FfmpegInfo {
  path: string;
  hasLibvpxVp9: boolean;
}
export interface GifProfile {
  maxWidth: number;
  fps: number;
  transparent: boolean;
  dither?: boolean;
}

const run = (command: string, args: string[], timeoutMs: number) =>
  new Promise<{ code: number | null; stdout: Buffer; stderr: string }>((resolve, reject) => {
    const child = spawn(command, args, { stdio: ['ignore', 'pipe', 'pipe'] });
    const stdout: Buffer[] = [];
    const stderr: Buffer[] = [];
    const timer = setTimeout(() => child.kill('SIGKILL'), timeoutMs);
    child.stdout.on('data', (c: Buffer) => stdout.push(c));
    child.stderr.on('data', (c: Buffer) => stderr.push(c));
    child.on('error', (e) => {
      clearTimeout(timer);
      reject(e);
    });
    child.on('close', (code) => {
      clearTimeout(timer);
      resolve({ code, stdout: Buffer.concat(stdout), stderr: Buffer.concat(stderr).toString('utf8') });
    });
  });

export const probeFfmpeg = async (ffmpegPath = 'ffmpeg'): Promise<FfmpegInfo | undefined> => {
  try {
    const { code, stdout } = await run(ffmpegPath, ['-hide_banner', '-decoders'], 10_000);
    return code === 0 ? { path: ffmpegPath, hasLibvpxVp9: /\blibvpx-vp9\b/.test(stdout.toString('utf8')) } : undefined;
  } catch {
    return undefined;
  }
};

const convertToGif = async (
  ffmpeg: FfmpegInfo,
  input: Buffer,
  profile: GifProfile,
  timeoutMs: number,
): Promise<Buffer> => {
  const transparent = profile.transparent && ffmpeg.hasLibvpxVp9;
  const filter = `fps=${profile.fps},scale=w='min(${profile.maxWidth},iw)':h=-1:flags=lanczos,split[a][b];[a]palettegen${transparent ? '=reserve_transparent=1' : ''}[p];[b][p]paletteuse=${[...(transparent ? ['alpha_threshold=128'] : []), `dither=${profile.dither === false ? 'none' : 'sierra2_4a'}`].join(':')}`;
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'tietie-ffmpeg-'));
  try {
    const inputPath = path.join(dir, 'input');
    const outputPath = path.join(dir, 'output.gif');
    await fs.writeFile(inputPath, input);
    const attempt = (forceLibvpx: boolean) =>
      run(
        ffmpeg.path,
        [
          '-hide_banner',
          '-loglevel',
          'error',
          '-nostdin',
          '-y',
          ...(forceLibvpx ? ['-c:v', 'libvpx-vp9'] : []),
          '-i',
          inputPath,
          '-an',
          '-vf',
          filter,
          '-loop',
          '0',
          '-f',
          'gif',
          outputPath,
        ],
        timeoutMs,
      );
    let result = await attempt(transparent);
    if (result.code !== 0 && transparent) result = await attempt(false);
    if (result.code !== 0) {
      throw new Error(
        `ffmpeg could not convert the file: ${result.code === null ? 'timed out' : result.stderr.trim().split('\n').pop() || `exit code ${result.code}`}`,
      );
    }
    return await fs.readFile(outputPath);
  } finally {
    await fs.rm(dir, { recursive: true, force: true }).catch(() => {});
  }
};

let queue: Promise<unknown> = Promise.resolve();
export const transcodeToGif = (
  ffmpeg: FfmpegInfo,
  input: Buffer,
  profile: GifProfile,
  timeoutMs = 60_000,
): Promise<Buffer> => {
  const task = queue.then(() => convertToGif(ffmpeg, input, profile, timeoutMs));
  queue = task.catch(() => {});
  return task;
};
