---
title: How to find errors in a log file, with a real example
order: 3
---
# How to find errors in a log file: a real example

To find errors in a log file when you don't know what to search for, look at its rare lines first. This walkthrough does that on a real SSH server log, and finds the one successful login among hundreds of failed ones.

The log is a 2,000-line sample from [Loghub](https://github.com/logpai/loghub), a public collection of real system logs. Download it to follow along:

```bash
curl -O https://raw.githubusercontent.com/logpai/loghub/master/OpenSSH/OpenSSH_2k.log
```

## 1. Summarize it

```console
$ logscan summarize OpenSSH_2k.log
2,000 lines -> 24 patterns (showing 24, ~1007 tokens)

Most frequent:
  [534c91ec]         414x  20.7%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Received disconnect from <IP>: <NUM>: <*> <*> <*>
  [94de912f]         384x  19.2%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:auth): authentication failure; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= <*> <*>
  [a7166b8e]         383x  19.1%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed password for <*> from <IP> port <NUM> <ID>
  [9b4351df]         135x   6.8%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:auth): check pass; user unknown
  [59cbc5fe]         135x   6.8%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed password for invalid user <*> from <IP> port <NUM> <ID>
  [e5820433]         113x   5.7%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Invalid user <*> from <IP>
  [0ff812b8]         113x   5.7%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: input_userauth_request: invalid user <*> [preauth]
  [2d680b76]         110x   5.5%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:auth): authentication failure; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= <*>
  [9832f055]          85x   4.2%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: reverse mapping checking getaddrinfo for <*> [<IP>] failed - POSSIBLE BREAK-IN ATTEMPT!
  [96eefef0]          45x   2.2%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: error: Received disconnect from <IP>: <NUM>: No more user authentication methods available. [preauth]
  [458a65f3]          34x   1.7%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Connection closed by <IP> [preauth]
  [b5a9d6d9]          10x   0.5%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Did not receive identification string from <IP>
  [4c42e171]           8x   0.4%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: PAM <NUM> more authentication <*> logname= uid=<NUM> euid=<NUM> tty=ssh ruser= rhost=<IP>
  [19289348]           7x   0.3%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: PAM service(sshd) ignoring max retries; <NUM> > <NUM>
  [a56424f2]           7x   0.3%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Received disconnect from <IP>: <NUM>: Closed due to user request. [preauth]
  [c1b20101]           4x   0.2%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed none for invalid user <*> from <IP> port <NUM> <ID>
  [5224f7b6]           3x   0.1%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Disconnecting: Too many authentication failures for <*> [preauth]
  [f8f2dd58]           2x   0.1%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: message repeated <NUM> times: [ Failed password for root from <IP> port <NUM> <ID>]
  [3c90b4f6]           2x   0.1%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: PAM <NUM> more authentication failures; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= <*> user=root
  [c0a8efd0]           2x   0.1%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: error: Received disconnect from <IP>: <NUM>: com.jcraft.jsch.JSchException: Auth fail [preauth]

Rare (possible anomalies):
  [84128150]           1x  first at line 1,869  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: fatal: Write failed: Connection reset by peer [preauth]
      e.g. Dec 10 11:03:53 LabSZ sshd[25457]: fatal: Write failed: Connection reset by peer [preauth]
  [4c962bfa]           1x  first at line 956  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Accepted password for fztu from <IP> port <NUM> <ID>
      e.g. Dec 10 09:32:20 LabSZ sshd[24680]: Accepted password for fztu from 119.137.62.142 port 49116 ssh2
  [b8ac4d22]           1x  first at line 957  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:session): session opened for user fztu by (uid=<NUM>)
      e.g. Dec 10 09:32:20 LabSZ sshd[24680]: pam_unix(sshd:session): session opened for user fztu by (uid=0)
  [da988132]           1x  first at line 965  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:session): session closed for user fztu
      e.g. Dec 10 09:45:06 LabSZ sshd[24680]: pam_unix(sshd:session): session closed for user fztu

Drill down: logscan show OpenSSH_2k.log <id>
```

Each pattern starts with `Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]:`. That is the date, server and process that every line begins with. logscan finds such a shared prefix by itself and ignores it when it compares lines. The message is the part after it.

The summary already tells a story:

- Someone is guessing passwords. There are hundreds of failures, for `root` and for users that don't exist.
- The rare section has one **accepted** password, for the user `fztu`, at line 956. In a log full of failed logins, that is the line to check.

## 2. Look at the rare line

Copy its id to see the original line:

```console
$ logscan show OpenSSH_2k.log 4c962bfa
[4c962bfa] 1x  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Accepted password for fztu from <IP> port <NUM> <ID>
first seen at line 956

  Dec 10 09:32:20 LabSZ sshd[24680]: Accepted password for fztu from 119.137.62.142 port 49116 ssh2
```

Then read everything from that SSH process, number 24680:

```console
$ grep 'sshd\[24680\]' OpenSSH_2k.log | tr -d '\r'
Dec 10 09:32:20 LabSZ sshd[24680]: Accepted password for fztu from 119.137.62.142 port 49116 ssh2
Dec 10 09:32:20 LabSZ sshd[24680]: pam_unix(sshd:session): session opened for user fztu by (uid=0)
Dec 10 09:45:06 LabSZ sshd[24680]: pam_unix(sshd:session): session closed for user fztu
```

The user `fztu` logged in with a password from 119.137.62.142 and stayed for 13 minutes. Is that address one of the attackers?

```console
$ grep 119.137.62.142 OpenSSH_2k.log | tr -d '\r'
Dec 10 09:32:20 LabSZ sshd[24680]: Accepted password for fztu from 119.137.62.142 port 49116 ssh2
Dec 10 09:45:06 LabSZ sshd[24761]: Received disconnect from 119.137.62.142: 11: disconnected by user
```

There is no failed password from it in this sample, so this looks like a normal login. The log alone can't prove it, so you would still ask the owner of the account.

## 3. Know what a summary can hide

The last line above, `disconnected by user`, is also the only one of its kind. But it isn't in the rare section, because it was counted in this pattern:

```text
[534c91ec]  414x  Received disconnect from <IP>: <NUM>: <*> <*> <*>
```

That is 413 lines that end in `Bye Bye [preauth]` and one that ends in `disconnected by user`. They have the same number of words and most of those words match, so they share a pattern. A row of `<*>` where you expect fixed words is the sign that different messages were merged.

To separate them, raise `--similarity`. It sets how alike two lines must be, and the default is 0.5:

```console
$ logscan summarize OpenSSH_2k.log --similarity 0.7 | grep 'Received disconnect'
  [3c190f55]         413x  20.6%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Received disconnect from <IP>: <NUM>: Bye Bye [preauth]
  [96eefef0]          45x   2.2%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: error: Received disconnect from <IP>: <NUM>: No more user authentication methods available. [preauth]
  [a56424f2]           7x   0.3%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Received disconnect from <IP>: <NUM>: Closed due to user request. [preauth]
  [c0a8efd0]           2x   0.1%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: error: Received disconnect from <IP>: <NUM>: com.jcraft.jsch.JSchException: Auth fail [preauth]
  [5f267214]           1x  first at line 964  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Received disconnect from <IP>: <NUM>: disconnected by user
      e.g. Dec 10 09:45:06 LabSZ sshd[24761]: Received disconnect from 119.137.62.142: 11: disconnected by user
```

Use the same `--similarity` with `show` afterwards, because the patterns and their ids depend on it.

If you already know the word that matters, `grep Accepted` is still the quickest check.

## The steps, for any log

1. Run `logscan summarize` and read the **Rare** section first.
2. Use `logscan show` to get the real lines and the line number of the first one.
3. Use `sed -n` or `grep` to read what happened around them.
4. If an important pattern has several `<*>` in a row, run it again with `--similarity 0.7`.

*Log sample: Jieming Zhu, Shilin He, Pinjia He, Jinyang Liu, Michael R. Lyu. [Loghub: A Large Collection of System Log Datasets for AI-driven Log Analytics](https://arxiv.org/abs/2008.06448). ISSRE, 2023.*
