# jira-teams-sync

Rust CLI that syncs a Jira ticket to Microsoft Teams Planner as a task.

## Usage

```bash
jira-teams-sync --ticket OFMKE-405
jira-teams-sync --ticket OFMKE-405 --bucket "Deployment"
jira-teams-sync --ticket OFMKE-405 --due 2026-07-15
jira-teams-sync --ticket OFMKE-405 --assign "Osteen Kimanzi"
```

## Setup

### 1. Credentials

**`~/.claude/jira.env`**
```bash
export JIRA_EMAIL="your@email.com"
export JIRA_BASE_URL="https://yourorg.atlassian.net"
export JIRA_API_TOKEN="your_token"
```

**`~/.claude/planner.env`**
```bash
export AZURE_CLIENT_ID="..."
export AZURE_TENANT_ID="..."
export AZURE_CLIENT_SECRET="..."
```

### 2. Config

Plan IDs, bucket IDs, and user IDs live in:
`~/.claude/skills/jira-teams-sync/scripts/config.json`

### 3. Azure App Permissions

The Azure app registration needs these **Application** permissions with admin consent:
- `Tasks.ReadWrite.All`
- `Group.Read.All`

### 4. Build

```bash
cargo build --release
cp target/release/jira-teams-sync ~/.local/bin/
```

## Supported Markets

| Market | Project Key |
|--------|------------|
| Kenya | OFMKE |
| Tanzania | OFMTZ |
| South Africa | OFMSA |
| Mozambique | OFMMOZ |
| Lesotho | OFMLES |
| Cameroon | OFMCAM |
| Ethiopia | OFMET |

## Bucket Auto-Detection

Task bucket is inferred from the ticket summary keywords:
- `deploy / release / production` → **Deployment**
- `bug / fix / error` → **System Bugs**
- `security / vulnerability` → **Security**
- everything else → **Development**

Override with `--bucket "Bucket Name"`.
