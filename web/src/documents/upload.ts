// Which files the inbox takes, shared by every place a bill can be uploaded.
// Word and Excel files are converted to PDF by the server when a converter
// is configured; the server reads the type from the bytes either way.
export const ACCEPT =
  'application/pdf,image/png,image/jpeg,image/gif,image/webp,image/tiff,.docx,.xlsx,application/vnd.openxmlformats-officedocument.wordprocessingml.document,application/vnd.openxmlformats-officedocument.spreadsheetml.sheet';
const MAX_BYTES = 25 * 1024 * 1024;
function isInvoiceFile(file: File): boolean {
  const type = file.type.toLowerCase();
  return (
    type === 'application/pdf' ||
    type.startsWith('image/') ||
    type === 'application/vnd.openxmlformats-officedocument.wordprocessingml.document' ||
    type === 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet' ||
    /\.(pdf|png|jpe?g|gif|webp|tiff?|docx|xlsx)$/i.test(file.name)
  );
}
/** Files this page will take, and a sentence for each one it will not. */
export function chosen(list: File[]): { ok: File[]; problems: string[] } {
  const ok: File[] = [];
  const problems: string[] = [];
  for (const file of list) {
    if (file.size > MAX_BYTES) problems.push(`${file.name} is larger than 25 MB`);
    else if (!isInvoiceFile(file)) problems.push(`${file.name} isn't a PDF, a photo, a Word file or an Excel file`);
    else ok.push(file);
  }
  return { ok, problems };
}
export function base64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(String(r.result).slice(String(r.result).indexOf(',') + 1));
    r.onerror = () => reject(r.error ?? new Error(`Couldn't read ${file.name}`));
    r.readAsDataURL(file);
  });
}
