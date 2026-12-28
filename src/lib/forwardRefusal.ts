type Translate = (key: string, params?: Record<string, string | number>) => string;

const PREFIX = 'forward_refused:';

/** D70: the backend refuses a cluster operation with a stable code (D31); this is its text in
 * the user's language. Any other error is returned as it came. */
export function errorText(error: unknown, t: Translate): string {
  const raw = String(error);
  if (!raw.startsWith(PREFIX)) return raw;
  try {
    const { state, service, target, saved, sent } = JSON.parse(raw.slice(PREFIX.length));
    const reason = t(`forward.refused.${state}`, { service, target: target ?? '', saved });
    return sent ? `${reason} ${t('forward.refused.partial', { sent })}` : reason;
  } catch {
    return raw;
  }
}

export const isRefusal = (error: unknown) => String(error).startsWith(PREFIX);
