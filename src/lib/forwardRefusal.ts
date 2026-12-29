type Translate = (key: string, params?: Record<string, string | number>) => string;

const PREFIX = 'forward_refused:';
const SECRET_PREFIX = 'secret_unread:';
const TIMEOUT_PREFIX = 'kubectl_timeout:';
const TARGET_PREFIX = 'invalid_target:';
const BUSY_PREFIX = 'colima_busy:';
const RECORD_PREFIX = 'colima_record:';
const WRITE_PREFIX = 'colima_record_write:';
const HELD_PREFIX = 'colima_record_busy:';
const BRIDGE_PREFIX = 'bridge_unverified:';

/** #400: why the S3 credential Secret was not read, and for a backup that nothing was sent. */
function secretText(body: string, t: Translate): string {
  const { code, saved, detail, backup } = JSON.parse(body);
  const parts = [t(`secret.unread.${code}`, { saved })];
  if (backup) parts.unshift(t('forward.refused.nothingDone'));
  if (code !== 'not_found') parts.push(t('secret.unread.detail', { detail }));
  return parts.join(' ');
}

/** #403, #412: a command that did not answer within its limit. After a write the outcome is
 * unknown; a `colima start` or `stop` was not stopped and still runs. */
function timeoutText(body: string, t: Translate): string {
  const { op, target, seconds, check, reported, uninstall, rollback, stack } = JSON.parse(body);
  const text = t(`kubectl.timeout.${op}`,
    { target, seconds, check, uninstall, rollback, stack });
  return reported ? `${text} ${t('kubectl.timeout.reported', { reported })}` : text;
}

export const isKubectlTimeout = (error: unknown) => String(error).startsWith(TIMEOUT_PREFIX);

/** #412: the note the backend puts inside a long failure (`bounded.rs`). */
const LEFT_OUT = /… \[(\d+) characters left out\] …/g;

/** #412: a start or stop refused because an earlier one still runs. */
export const isColimaBusy = (error: unknown) => String(error).startsWith(BUSY_PREFIX);

/** D70: the backend refuses a cluster operation with a stable code (D31); this is its text in
 * the user's language. Any other error is returned as it came. */
export function errorText(error: unknown, t: Translate): string {
  const raw = String(error);
  const secret = raw.startsWith(SECRET_PREFIX);
  const timeout = raw.startsWith(TIMEOUT_PREFIX);
  const invalid = raw.startsWith(TARGET_PREFIX);
  const bridge = raw.startsWith(BRIDGE_PREFIX);
  if (isColimaBusy(raw)) return t(`colima.busy.${raw.slice(BUSY_PREFIX.length)}`);
  if (raw.startsWith(WRITE_PREFIX)) {
    return t('colima.recordWrite', { detail: raw.slice(WRITE_PREFIX.length) });
  }
  if (raw.startsWith(HELD_PREFIX)) {
    return t('colima.recordBusy', { path: raw.slice(HELD_PREFIX.length) });
  }
  if (raw.startsWith(RECORD_PREFIX)) {
    return t('colima.record', { path: raw.slice(RECORD_PREFIX.length) });
  }
  if (!secret && !timeout && !invalid && !bridge && !raw.startsWith(PREFIX)) {
    return raw.replace(LEFT_OUT, (_, count) => t('error.leftOut', { count }));
  }
  try {
    // #413: provisioning refused because no bridge address is verified.
    // The reason and what was said are on the card: their sentences point at text shown there.
    if (bridge) return t('deployTarget.bridgeRefused');
    // #413: a context or namespace refused before any kubectl ran.
    if (invalid) {
      const { field, value } = JSON.parse(raw.slice(TARGET_PREFIX.length));
      return t(`deployTarget.invalid.${field}`, { value });
    }
    if (timeout) return timeoutText(raw.slice(TIMEOUT_PREFIX.length), t);
    if (secret) return secretText(raw.slice(SECRET_PREFIX.length), t);
    const { state, service, target, saved, sent, push_error, port } =
      JSON.parse(raw.slice(PREFIX.length));
    const upload = String(state).endsWith('_upload');
    const parts = [
      t(`forward.refused.${state}`, { service, target: target ?? '', saved, port: port ?? '' }),
    ];
    // "Nothing was done" only when nothing was accepted; an upload state has sent data.
    if (!upload) parts.unshift(t(sent ? 'forward.refused.stopped' : 'forward.refused.nothingDone'));
    if (sent) parts.push(t('forward.refused.partial', { sent }));
    // The upload states also say how the upload itself ended.
    if (upload) {
      parts.push(push_error
        ? t('forward.refused.uploadFailed', { error: push_error })
        : t('forward.refused.uploadReportedDone'));
    }
    return parts.join(' ');
  } catch {
    return raw;
  }
}

export const isRefusal = (error: unknown) => String(error).startsWith(PREFIX);
