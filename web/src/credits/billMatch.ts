// A recording dialog can finish on the vendor or document page. Carry its
// short match-check window across in-app navigation to the affected bill.
export const matchCheckInterval = 5000;
export const matchCheckCount = 3;
const pending = new Map<string, number>();

export function expectCreditBillMatch(billId: string) {
  window.clearTimeout(pending.get(billId));
  pending.set(billId, window.setTimeout(() => pending.delete(billId), matchCheckInterval * matchCheckCount));
}

export function shouldCheckCreditBill(billId: string) {
  return pending.has(billId);
}
