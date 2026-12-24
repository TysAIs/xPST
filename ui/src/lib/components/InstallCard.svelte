<script>
  // Install affordance (docs/MVP-CUT.md §3 M2). The button only appears when
  // the browser actually offers an install prompt in a secure context; over
  // LAN HTTP the card says "Installable over HTTPS" instead of hiding the
  // fact, and on iOS it gives the Add to Home Screen steps plus the honest
  // note that a PWA cannot receive shares from other apps.
  import { onMount } from "svelte";
  import Card from "./Card.svelte";
  import { shellAvailable } from "../native.js";
  import { installAffordance, isIos, isStandalone, shareCapability } from "../pwa.js";

  let promptEvent = $state(null);
  let secureContext = $state(false);
  let standalone = $state(false);
  let ios = $state(false);
  const shell = shellAvailable();

  const affordance = $derived(
    installAffordance({
      secureContext,
      standalone,
      ios,
      shell,
      promptAvailable: Boolean(promptEvent),
    })
  );
  const share = $derived(shareCapability({ ios }));

  function onBeforeInstallPrompt(event) {
    // Keep the event so the button can call prompt() on a user gesture.
    event.preventDefault();
    promptEvent = event;
  }

  function onInstalled() {
    promptEvent = null;
    standalone = true;
  }

  async function install() {
    if (!promptEvent) return;
    const event = promptEvent;
    promptEvent = null;
    try {
      await event.prompt();
      const choice = await event.userChoice;
      if (choice?.outcome === "accepted") standalone = true;
    } catch {
      // A dismissed or failed prompt leaves the card in its honest state.
    }
  }

  onMount(() => {
    secureContext = Boolean(window.isSecureContext);
    standalone = isStandalone(window);
    ios = isIos(navigator);
    window.addEventListener("beforeinstallprompt", onBeforeInstallPrompt);
    window.addEventListener("appinstalled", onInstalled);
    return () => {
      window.removeEventListener("beforeinstallprompt", onBeforeInstallPrompt);
      window.removeEventListener("appinstalled", onInstalled);
    };
  });
</script>

<Card title="Install" description="xPST can run as an installed app on a phone or desktop browser.">
  <p class="xpst-card__description" data-install-state={affordance.kind}>{affordance.detail}</p>
  {#if affordance.kind === "prompt"}
    <div class="xpst-update-actions">
      <button type="button" class="xpst-button" onclick={install}>{affordance.label}</button>
    </div>
  {:else if affordance.kind === "ios-manual"}
    <ol class="xpst-install-steps">
      {#each affordance.steps as step (step)}<li>{step}</li>{/each}
    </ol>
  {:else if affordance.kind === "https-required"}
    <p class="xpst-card__description">{affordance.label}.</p>
  {/if}
  <p class="xpst-card__description">
    {share.detail} Sharing from another app into xPST is not available on iOS: WebKit has no Web Share Target.
  </p>
</Card>
