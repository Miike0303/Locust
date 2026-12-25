/** How much is done, rounded down: 100 only when nothing is left. */
export function wholePercent(done: number, total: number): number {
  return total > 0 ? Math.min(100, Math.floor(done * 100 / total)) : 0;
}
