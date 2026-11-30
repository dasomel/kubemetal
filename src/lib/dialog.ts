import * as plugin from '@tauri-apps/plugin-dialog';

/**
 * The only place the app talks to the dialog plugin. Native macOS dialogs are modal and grow
 * with their text: a 60-line helm output pushed the OK button off-screen, so the dialog could
 * not be dismissed and the whole app stopped taking clicks (owner report, 2026-11-30).
 * Every dialog text is clamped here so no caller can do that again, whatever a backend returns.
 */
export const DIALOG_MAX_LINES = 14;
export const DIALOG_MAX_CHARS = 900;

/** Keeps the start of the text (where the app's own sentence is) and says what was cut. */
export function clampDialogText(text: string): string {
  const lines = text.split('\n');
  let out = lines.slice(0, DIALOG_MAX_LINES).join('\n');
  if (out.length > DIALOG_MAX_CHARS) out = out.slice(0, DIALOG_MAX_CHARS);
  const cut = text.length - out.length;
  return cut > 0 ? `${out.trimEnd()}\n… (+${cut})` : text;
}

type MessageOptions = Parameters<typeof plugin.message>[1];
type AskOptions = Parameters<typeof plugin.ask>[1];
type ConfirmOptions = Parameters<typeof plugin.confirm>[1];

export const message = (text: string, options?: MessageOptions) =>
  plugin.message(clampDialogText(text), options);
export const ask = (text: string, options?: AskOptions) => plugin.ask(clampDialogText(text), options);
export const confirm = (text: string, options?: ConfirmOptions) =>
  plugin.confirm(clampDialogText(text), options);
