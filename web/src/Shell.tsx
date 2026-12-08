import { useAccessVersion } from './permissions';
import { settingsHome, useNavigation } from './navigation';
import { CommandMenu, SettingsShortcut } from './CommandMenu';
import { Icon } from '@astryxdesign/core/Icon';
import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react';
import { useLocation, useMatch, useNavigate } from 'react-router';
import { auth, run } from './api/client';
import { AppShell, useAppShellMobile } from '@astryxdesign/core/AppShell';
import { SideNav, SideNavItem, SideNavSection, useSideNavRenderMode } from '@astryxdesign/core/SideNav';
import { DropdownMenu, type DropdownMenuProps } from '@astryxdesign/core/DropdownMenu';
import { useSession } from './session';
import { NavIcon } from './NavIcon';
import { Kbd } from '@astryxdesign/core/Kbd';

/** Typing in a field never starts a shortcut. */
function typing(e: KeyboardEvent) {
  const el = e.target as HTMLElement | null;
  return !!el && (el.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName));
}

/** G then S opens settings, as in Linear. Caught before the page's own keys,
 * so the S never reaches a page that uses it. */
function useShellShortcuts(go: () => void, toggle: () => void, open: boolean, enabled: boolean) {
  useEffect(() => {
    let armed = 0;
    const onKey = (e: KeyboardEvent) => {
      const mac = /Mac|iPhone|iPad|iPod/.test(navigator.platform);
      if (enabled && e.key.toLowerCase() === 'k' && (mac ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey)
        && !e.altKey && !e.shiftKey && !e.isComposing) {
        armed = 0;
        e.preventDefault();
        e.stopPropagation();
        if (!e.repeat) toggle();
        return;
      }
      if (open || e.metaKey || e.ctrlKey || e.altKey || e.defaultPrevented || typing(e)) return;
      const key = e.key.toLowerCase();
      if (key === 's' && armed && Date.now() - armed < 1200) {
        armed = 0;
        e.preventDefault();
        e.stopPropagation();
        go();
        return;
      }
      armed = key === 'g' && !e.shiftKey ? Date.now() : 0;
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [go, toggle, open, enabled]);
}

/** On mobile, anchor a requested company menu to the visible copy of the header. */
function CompanyMenu(props: DropdownMenuProps) {
  const mode = useSideNavRenderMode();
  const { isMobile, isMobileNavOpen } = useAppShellMobile();
  const active = !isMobile || (isMobileNavOpen ? mode === 'drawer' : mode === 'topbar');
  return <DropdownMenu {...props} isMenuOpen={active && props.isMenuOpen} onOpenChange={active ? props.onOpenChange : undefined} />;
}

/** Up to two initials, for a company mark or a person's avatar. */
const initials = (name: string) => name.trim().split(/\s+/).slice(0, 2).map(word => word[0]).join('').toUpperCase();

export function Shell({ children }: { children: ReactNode }) {
  const { me, signOut } = useSession();
  const access = useAccessVersion();
  const { pathname, search } = useLocation();
  const navigate = useNavigate();
  const { main, settings } = useNavigation();
  const sections = settings.flatMap(group => group.items);
  const people = sections.find(i => i.href === '/settings/people');
  const menuEnabled = !useMatch('/connect/authorize');
  const [menuOpen, setMenuOpen] = useState(false);
  const toggle = useCallback(() => setMenuOpen(open => !open), []);
  const inSettings = pathname === '/settings' || pathname.startsWith('/settings/');
  // Where "Back to app" returns: the last page outside settings.
  const back = useRef('/');
  if (!inSettings) back.current = pathname + search;
  const openSettings = useCallback(() => navigate(settingsHome.href), [navigate]);
  useShellShortcuts(openSettings, toggle, menuOpen, menuEnabled);
  const [waiting, setWaiting] = useState<number | null>(null);
  const backToApp = { href: back.current, label: 'Back to app' };
  const [companyOpen, setCompanyOpen] = useState(false);
  function showCompanies() {
    if (inSettings) navigate(back.current);
    setCompanyOpen(true);
  }
  const searchControl = menuEnabled && <button type="button" className="payvy-search-trigger" aria-haspopup="dialog"
    onClick={() => setMenuOpen(true)}><Icon icon="search" size="sm" />Search<Kbd keys="mod+k" aria-hidden /></button>;

  useEffect(() => {
    let live = true;
    let request = 0;
    const refresh = () => {
      const current = ++request;
      run<{ count: number }>('inbox.get', {})
        .then(r => { if (live && current === request) setWaiting(r.result.count); })
        .catch(() => { if (live && current === request) setWaiting(null); });
    };
    refresh();
    window.addEventListener('payvy:changed', refresh);
    return () => { live = false; window.removeEventListener('payvy:changed', refresh); };
  }, [pathname, access]);
  // Other companies this address belongs to. Switching starts a new session
  // there (the server checks membership), then reloads into it.
  const others = (me.companies ?? []).filter(c => c.id !== me.organization.id);
  const switchItems = others.length ? [
    { type: 'divider' as const },
    ...others.map(c => ({
      label: `Switch to ${c.name}`,
      onClick: () => { auth.switchTo(c.id).then(() => window.location.assign('/'), () => window.location.assign('/sign-in')); },
    })),
  ] : [];
  return (
    <>
    <AppShell
      contentPadding={0}
      variant="section"
      className="payvy-shell"
      sideNav={inSettings ? (
        <SideNav
          header={<div className="payvy-settings-back"><SideNavItem
            {...backToApp}
            icon={<svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden="true"><path d="M10 3 5 8l5 5" /></svg>}
          />{searchControl}</div>}
        >
          {settings.map(g => (
            <SideNavSection key={g.title} title={g.title}>
              {g.items.map(i => (
                <SideNavItem key={i.href} label={i.label} href={i.href} isSelected={pathname.startsWith(i.href)} />
              ))}
            </SideNavSection>
          ))}
        </SideNav>
      ) : (
        <SideNav
          header={<div className="payvy-company-menu"><CompanyMenu isMenuOpen={companyOpen} onOpenChange={setCompanyOpen}
            renderTrigger={props => <button {...props} className="payvy-company-switcher" aria-label={`${me.organization.name}, company menu`}>
              <span className="payvy-company-mark" aria-hidden="true">{initials(me.organization.name)}</span>
              <span className="payvy-company-label"><strong>{me.organization.name}</strong><span>Company</span></span>
              <svg width="14" height="18" viewBox="0 0 14 18" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden="true"><path d="m4 6 3-3 3 3m-6 6 3 3 3-3" /></svg>
            </button>}
            items={[
              { ...settingsHome, endContent: <SettingsShortcut /> },
              ...(people ? [{ href: people.href, label: 'Invite and manage people' }] : []),
              ...switchItems,
            ]}
          />{searchControl}</div>}
          footer={
            <div className="payvy-nav-footer"><DropdownMenu
              placement="end"
              alignment="end"
              menuWidth={240}
              renderTrigger={props => <button {...props} className="payvy-company-switcher payvy-account-switcher" aria-label={`${me.person.name}, account menu`}>
                <span className="payvy-avatar" aria-hidden="true">{initials(me.person.name)}</span>
                <span className="payvy-company-label"><strong>{me.person.name}</strong><span>{me.person.email}</span></span>
                <svg width="14" height="18" viewBox="0 0 14 18" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden="true"><path d="m4 6 3-3 3 3m-6 6 3 3 3-3" /></svg>
              </button>}
              header={<div className="payvy-account-header">
                <span className="payvy-avatar" aria-hidden="true">{initials(me.person.name)}</span>
                <span className="payvy-company-label"><strong>{me.person.name}</strong><span>{me.person.email}</span></span>
              </div>}
              items={[
                ...sections.filter(i => ['/settings/preferences', '/settings/billing', '/settings/notifications'].includes(i.href)),
                { ...settingsHome, endContent: <SettingsShortcut /> },
                { type: 'divider' as const },
                { label: 'Sign out', onClick: signOut },
              ]}
            /></div>
          }
        >
          <SideNavSection title="Workspace">
            {main.map((n) => (
              <SideNavItem
                key={n.href}
                label={n.label}
                icon={<NavIcon name={n.icon} />}
                endContent={n.href === '/' && waiting !== null ? <span className="payvy-nav-count" aria-label={`${waiting} waiting`}>{waiting}</span> : undefined}
                href={n.href}
                isSelected={n.href === '/' ? pathname === '/' : pathname.startsWith(n.href)}
              />
            ))}
          </SideNavSection>
        </SideNav>
      )}
    >
      {inSettings ? <div className="payvy-settings">{children}</div> : children}
    </AppShell>
    {menuEnabled && menuOpen && <CommandMenu key={[access, me.organization.id, me.features.purchase_orders].join('|')} main={main} settings={sections}
      back={inSettings ? backToApp : undefined} canSwitch={others.length > 0} onSwitch={showCompanies}
      onClose={() => setMenuOpen(false)} />}
    </>
  );
}
