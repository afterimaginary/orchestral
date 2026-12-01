---
name: init
description: Set up Orchestral in this project. Checks claude, gh, git and folder trust, creates the owner's policy file and installs the pre-push hook that stops workers pushing to main.
disable-model-invocation: true
allowed-tools: Bash(${CLAUDE_PLUGIN_ROOT}/bin/orchestral *)
---

# Set up Orchestral

1. Run `${CLAUDE_PLUGIN_ROOT}/bin/orchestral init` by that full path, so its hook names this plugin's binary rather than another `orchestral` on `PATH`.
2. If it refuses, show the owner its `refused:` and `fix:` lines and stop.
3. Otherwise tell the owner, in a few lines:
   - the policy file `init` named, and that `fleet_token_budget` there needs a value: the tokens the fleet may use in a run, or `off` for no budget
   - that they can add their own rules in plain words below the settings, such as "Ask me before changing auth or billing."
   - the next step: `/orchestral:orchestrate plan from <brief>`, or `/orchestral:orchestrate` to work through the open issues
