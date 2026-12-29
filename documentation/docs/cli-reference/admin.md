---
title: admin
---

Use [`magic login`](login.md#magicmtn-enterprise) to sign in to your Enterprise workspace. Run [`magic whoami`](whoami.md) to confirm that your account has the admin role.

## List accounts and access policies

```sh
magic admin users list
magic admin policies list
```

The user list includes service accounts and disabled accounts. The policy list shows the sign-in method, passkey availability, invitation settings and who assigns roles. Add `--format json` to either command for scripts.

## Invite a user

```sh
magic admin users invite alice@example.org --role member
```

Share the link privately with the recipient. It expires in 15 minutes and works once. Choose `viewer`, `member` or `admin` for `--role`. The default is `viewer`. If your organization uses OIDC, assign access through your identity provider.
