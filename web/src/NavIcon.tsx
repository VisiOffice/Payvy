// A small, consistent set for the product's navigation; decorative beside labels.
const paths = {
  inbox: <><path d="M4 4h16v12l-3 4H7l-3-4Z" /><path d="M4 14h5l1 3h4l1-3h5" /></>,
  documents: <><path d="M7 3h7l4 4v14H7Z" /><path d="M14 3v5h4M10 12h5M10 16h5" /></>,
  bills: <><path d="M6 3l3 2 3-2 3 2 3-2v18l-3-2-3 2-3-2-3 2Z" /><path d="M9 9h6M9 13h6" /></>,
  vendors: <><circle cx="9" cy="8" r="3" /><path d="M3 20v-2a6 6 0 0 1 12 0v2M16 5a3 3 0 0 1 0 6M18 15a5 5 0 0 1 3 5" /></>,
  orders: <><rect x="5" y="4" width="14" height="17" rx="2" /><path d="M9 4a3 3 0 0 1 6 0M9 11h6M9 15h6" /></>,
  requests: <><path d="M6 3h9l3 3v15H6Z" /><path d="M9 10h6M9 14h4" /><circle cx="17" cy="17" r="3.5" /><path d="M17 15.5v3M15.5 17h3" /></>,
  start: <><circle cx="12" cy="12" r="9" /><path d="m8 12.5 3 3 5-6" /></>,
  workflows: <><rect x="3" y="3" width="6" height="6" rx="1.5" /><rect x="15" y="15" width="6" height="6" rx="1.5" /><path d="M9 6h6a3 3 0 0 1 3 3v6M6 9v9h9" /></>,
  batches: <><path d="M4 7h16M4 12h16M4 17h10" /><path d="m17 15 3 3-3 3" /></>,
};
// Solid silhouettes with cutouts keep the small command menu glyphs legible.
const filled = {
  inbox: 'M4 4h16l2 11-3 5H5l-3-5zm.5 10 2.2 4h10.6l2.2-4H15l-1 2h-4l-1-2z',
  documents: 'M5 2h9l5 5v15H5zm9 2v4h4zM8 12v1.5h8V12zm0 4v1.5h6V16z',
  bills: 'M5 2l3.5 2 3.5-2 3.5 2L19 2v20l-3.5-2-3.5 2-3.5-2L5 22zm3 6v1.5h8V8zm0 5v1.5h6V13z',
  vendors: 'M9 3a4 4 0 1 0 0 8 4 4 0 0 0 0-8zm-8 17a8 8 0 0 1 16 0zm15-9a4 4 0 1 0 0-8 6 6 0 0 1 0 8zm1 2a7 7 0 0 1 6 7h-4a10 10 0 0 0-2-7z',
  orders: 'M8 3h1a3 3 0 0 1 6 0h3a2 2 0 0 1 2 2v16H4V5a2 2 0 0 1 2-2zm0 6v2h8V9zm0 5v2h6v-2z',
  requests: 'M5 2h10l4 4v16H5zm6 7v3H8v2h3v3h2v-3h3v-2h-3V9z',
  start: 'M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20zm-5 10 1.5-1.5 2.5 2.5 4.5-5 1.5 1.5-6 6.5z',
  batches: 'M3 4h18v4H3zm0 6h18v4H3zm0 6h12v4H3z',
  settings: 'm10 2 4 0 .7 2.6 2 .9 2.4-.9 2 3.5-1.8 1.9.2 2-.2 2 1.8 1.9-2 3.5-2.4-.9-2 .9L14 22h-4l-.7-2.6-2-.9-2.4.9-2-3.5 1.8-1.9-.2-2 .2-2-1.8-1.9 2-3.5 2.4.9 2-.9zM12 8a4 4 0 1 0 0 8 4 4 0 0 0 0-8z',
  upload: 'M12 2 5 9h5v7h4V9h5zM3 15h3v4h12v-4h3v7H3z',
  switch: 'm15 2 6 6-6 6v-4H4V6h11zm-6 20-6-6 6-6v4h11v4H9z',
};
export type NavIconName = keyof typeof filled | keyof typeof paths;
export function NavIcon({ name, solid }: { name: NavIconName; solid?: boolean }) {
  if (name in filled && (solid || !(name in paths))) {
    return <svg width="18" height="18" viewBox="0 0 24 24" fill="currentColor" fillRule="evenodd" aria-hidden="true">
      <path d={filled[name as keyof typeof filled]} />
    </svg>;
  }
  return <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">{paths[name as keyof typeof paths]}</svg>;
}
