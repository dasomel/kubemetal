type Translate = (key: string, params?: Record<string, string | number>) => string;

const PREFIX = 'forward_refused:';
const SECRET_PREFIX = 'secret_unread:';

/** #400: why the S3 credential Secret was not read, and for a backup that nothing was sent. */
function secretText(body: string, t: Translate): string {
  const { code, saved, detail, backup } = JSON.parse(body);
  const parts = [t(`secret.unread.${code}`, { saved })];
  if (backup) parts.unshift(t('forward.refused.nothingDone'));
  if (code !== 'not_found') parts.push(t('secret.unread.detail', { detail }));
  return parts.join(' ');
}

/** D70: the backend refuses a cluster operation with a stable code (D31); this is its text in
 * the user's language. Any other error is returned as it came. */
export function errorText(error: unknown, t: Translate): string {
  const raw = String(error);
  const secret = raw.startsWith(SECRET_PREFIX);
  if (!secret && !raw.startsWith(PREFIX)) return raw;
  try {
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
