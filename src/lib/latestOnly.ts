/** #403: reads overlap while a cluster is slow. Call the result when a read starts; what it
 * returns says whether the answer may be applied: not after a later read's answer was. */
export function latestOnly() {
  let started = 0;
  let applied = 0;
  return () => {
    const mine = ++started;
    return () => {
      if (mine < applied) return false;
      applied = mine;
      return true;
    };
  };
}
