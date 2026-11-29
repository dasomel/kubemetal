/** Decimal units (1 GB = 10^9 bytes), matching Hugging Face and the backend's D57
 * disk-check message, so the same number reads the same everywhere. */
export const formatSize = (bytes: number): string => {
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(1)} GB`;
  if (bytes >= 1e6) return `${(bytes / 1e6).toFixed(0)} MB`;
  if (bytes >= 1e3) return `${(bytes / 1e3).toFixed(0)} KB`;
  return `${bytes} B`;
};
