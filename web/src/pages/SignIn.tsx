import { useEffect, useRef, useState } from 'react';
import { useLocation, useNavigate } from 'react-router';
import { usePageTitle } from '../title';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Center } from '@astryxdesign/core/Center';
import { Heading } from '@astryxdesign/core/Heading';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { ApiError, auth, isChoice, isSsoRedirect, type Choice, type Me } from '../api/client';

const TRIED_SSO = 'payvy.sso.tried';

const SSO_ERROR_COPY: Record<string, string> = {
  account:
    "Your account couldn't be matched in this company. Ask an Admin to check that you're listed as a person here or reset your sign-in binding.",
  expired:
    'That sign-in attempt expired or was opened in a different browser. Try signing in again.',
  provider:
    "Your company's identity provider returned an error or couldn't be verified. Try again, or ask an Admin to check single sign-on settings.",
};

/**
 * Asks for a sign-in link, and opens one: the emailed link lands here with
 * its token after `#`, which never leaves the browser until it's posted.
 */
export function SignIn({ onSignedIn }: { onSignedIn: (me: Me) => void }) {
  usePageTitle('Sign in');
  const navigate = useNavigate();
  const location = useLocation();
  const params = new URLSearchParams(location.search);
  const requested = (location.state as { from?: string } | null)?.from ?? params.get('return_to');
  const ssoErrorParam = params.get('sso_error');
  const isBillRoute = Boolean(requested && /^\/bills\/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(requested));
  const isConnectRoute = Boolean(requested && requested.startsWith('/connect/authorize?') && !requested.startsWith('//'));
  const from = requested && (isBillRoute || isConnectRoute) ? requested : '/';
  const token = new URLSearchParams(location.hash.slice(1)).get('token');

  const [email, setEmail] = useState('');
  const [sent, setSent] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [ssoError, setSsoError] = useState<string | null>(ssoErrorParam);
  // After this tab was sent to a company's provider, offer the emailed link
  // too: the address may belong to another company that has no provider.
  const [triedSso] = useState(() => {
    try {
      return sessionStorage.getItem(TRIED_SSO) === '1';
    } catch {
      return false;
    }
  });
  const [byLink, setByLink] = useState(false);
  const [redeeming, setRedeeming] = useState(Boolean(token));
  const [choice, setChoice] = useState<Choice | null>(null);
  const redeemed = useRef(false);

  useEffect(() => {
    setSsoError(ssoErrorParam);
  }, [ssoErrorParam]);

  useEffect(() => {
    // Once, even under StrictMode's double effect: a link works only once.
    if (!token || redeemed.current) return;
    redeemed.current = true;
    // Take the token out of the address bar and history.
    window.history.replaceState(null, '', '/sign-in');
    auth
      .redeem(token)
      .then((r) => {
        if (isChoice(r)) {
          // The address belongs to several companies: pick one.
          setChoice(r);
          setRedeeming(false);
          return;
        }
        onSignedIn(r);
        navigate(from, { replace: true });
      })
      .catch((e) => {
        setError(e instanceof ApiError ? e.message : 'Signing in failed. Try again.');
        setRedeeming(false);
      });
  }, [token, onSignedIn, navigate, from]);

  async function ask() {
    setError(null);
    try {
      const r = await auth.requestLink(email, from, byLink);
      if (isSsoRedirect(r)) {
        try {
          sessionStorage.setItem(TRIED_SSO, '1');
        } catch {
          // Without storage the option simply isn't offered on return.
        }
        window.location.assign(r.sso_redirect);
        return;
      }
      setSent(r.message);
    } catch (e) {
      setError(e instanceof ApiError ? e.message : 'Something went wrong. Try again.');
    }
  }

  async function pick(orgId: string) {
    if (!choice) return;
    setError(null);
    setRedeeming(true);
    try {
      const me = await auth.choose(choice.ticket, orgId);
      onSignedIn(me);
      navigate(from, { replace: true });
    } catch (e) {
      setError(e instanceof ApiError ? e.message : 'Signing in failed. Try again.');
      setRedeeming(false);
      // An expired ticket can't pick again; start over with a new link.
      if (e instanceof ApiError && e.code === 'link_expired') setChoice(null);
    }
  }

  if (ssoError) {
    const reason = SSO_ERROR_COPY[ssoError] ?? SSO_ERROR_COPY.provider;
    const back = (link: boolean) => {
      setByLink(link);
      setSsoError(null);
      navigate('/sign-in', { replace: true });
    };
    return (
      <Center height="100%">
        <div>
          <div className="payvy-signin-brand">
            <div className="payvy-wordmark">
              Payvy<span>.</span>
            </div>
            <Text type="supporting">Your bills. Your bank. Your rules.</Text>
          </div>
          <Card width={420} maxWidth="calc(100vw - 32px)" padding={6}>
            <VStack gap={4}>
              <Heading level={1}>We couldn&apos;t sign you in through your company&apos;s provider</Heading>
              <Text type="supporting">{reason}</Text>
              <Button label="Back to sign in" variant="primary" width="100%" onClick={() => back(false)} />
              <Button label="Use an emailed link instead" variant="ghost" width="100%" onClick={() => back(true)} />
            </VStack>
          </Card>
        </div>
      </Center>
    );
  }

  if (redeeming) {
  return (
      <Center height="100%">
        <Spinner size="lg" label="Signing you in" />
      </Center>
    );
  }

  return (
    <Center height="100%">
      <div>
        <div className="payvy-signin-brand">
          <div className="payvy-wordmark">
            Payvy<span>.</span>
          </div>
          <Text type="supporting">Your bills. Your bank. Your rules.</Text>
        </div>
        <Card width={400} maxWidth="calc(100vw - 32px)" padding={6}>
          <VStack gap={4}>
            <Heading level={1}>{choice ? 'Choose a company' : 'Sign in to Payvy'}</Heading>
            {error && <Banner status="error" title={error} />}
            {choice ? (
              <VStack gap={3}>
                <Text type="supporting">Your address belongs to more than one company. Pick one; you can switch later from the company menu.</Text>
                {choice.choose.map((c) => (
                  <Button key={c.id} label={c.name} variant="secondary" width="100%" clickAction={() => pick(c.id)} />
                ))}
              </VStack>
            ) : sent ? (
              <VStack gap={3}>
                <Text>{sent}</Text>
                <Text type="supporting">Check {email}. You can close this tab.</Text>
                <Button label="Use a different address" variant="ghost" onClick={() => setSent(null)} />
              </VStack>
            ) : (
              <VStack gap={3}>
                <Text type="supporting">
                  {byLink
                    ? "We'll email you a link, without going through a company's provider. A company that requires its provider won't be offered."
                    : "We'll email you a link. No password needed."}
                </Text>
                <TextInput
                  label="Work email"
                  type="email"
                  value={email}
                  onChange={setEmail}
                  onEnter={ask}
                  autoComplete="email"
                  hasAutoFocus
                />
                <Button
                  label="Email me a link"
                  variant="primary"
                  clickAction={ask}
                  isDisabled={!email.includes('@')}
                  width="100%"
                />
                {triedSso && !byLink && (
                  <Button label="Use an emailed link instead" variant="ghost" width="100%" onClick={() => setByLink(true)} />
                )}
              </VStack>
            )}
            {from !== '/' && !sent && (
              <Text type="supporting">
                {isConnectRoute
                  ? "After signing in you'll return to approve the agent connection."
                  : `After signing in you'll go back to ${from}.`}
              </Text>
            )}
          </VStack>
        </Card>
      </div>
    </Center>
  );
}
