/** Decimal units (1 GB = 10^9 bytes), matching Hugging Face and the backend's D57
 * disk-check message, so the same number reads the same everywhere. The unit is
 * chosen by the *rounded* value, so 999.6 MB reads "1.0 GB", never "1000 MB". */
export const formatSize = (bytes: number): string => {
  if (Math.round(bytes / 1e6) >= 1000) return `${(bytes / 1e9).toFixed(1)} GB`;
  if (Math.round(bytes / 1e3) >= 1000) return `${Math.round(bytes / 1e6)} MB`;
  if (bytes >= 1000) return `${Math.round(bytes / 1e3)} KB`;
  return `${bytes} B`;
};
