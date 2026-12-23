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
$ logscan summarize OpenSSH_2k.log | head -9
2,000 lines -> 14 patterns (showing 14, ~578 tokens)

Most frequent:
  [2ce28819]         494x  24.7%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: <*> <*> <*> <*> <*> <*> <*> <*> <*>
  [bc5e9973]         426x  21.3%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: <*> <*> <*> <*> <*> <*> <*> <*>
  [43b52520]         395x  19.8%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: <*> <*> <*> <*> <*>
  [94de912f]         384x  19.2%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:auth): authentication failure; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= <*> <*>
  [cbb7829a]         139x   7.0%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed <*> for invalid user <*> from <IP> port <NUM> <ID>
  [9832f055]          85x   4.2%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: reverse mapping checking getaddrinfo for <*> [<IP>] failed - POSSIBLE BREAK-IN ATTEMPT!
...
```

The `!!` lines already show failed passwords. But the top three patterns are nearly all `<*>`, so they say nothing. Unrelated messages were grouped together.

This happens when every line starts with the same long prefix. Here, `Dec 10 06:55:46 LabSZ sshd[24200]:` is five words that look the same on every line once the numbers are replaced. By default half of the words have to match, so a message of up to five words can be grouped with any other of the same length.

## 2. Make the grouping stricter

`--similarity` sets how alike two lines must be to share a pattern. The default is 0.5. If you see patterns full of `<*>`, try 0.7:

```console
$ logscan summarize OpenSSH_2k.log --similarity 0.7
2,000 lines -> 21 patterns (showing 21, ~878 tokens)

Most frequent:
  [534c91ec]         414x  20.7%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Received disconnect from <IP>: <NUM>: <*> <*> <*>
  [94de912f]         384x  19.2%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:auth): authentication failure; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= <*> <*>
  [a395b13b]         384x  19.2%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: <*> password for <*> from <IP> port <NUM> <ID>
  [f01269aa]         147x   7.3%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: <*> <*> <*> <*> [preauth]
  [cbb7829a]         139x   7.0%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed <*> for invalid user <*> from <IP> port <NUM> <ID>
  [9b4351df]         135x   6.8%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:auth): check pass; user unknown
  [e5820433]         113x   5.7%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Invalid user <*> from <IP>
  [2d680b76]         110x   5.5%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:auth): authentication failure; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= <*>
  [9832f055]          85x   4.2%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: reverse mapping checking getaddrinfo for <*> [<IP>] failed - POSSIBLE BREAK-IN ATTEMPT!
  [96eefef0]          45x   2.2%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: error: Received disconnect from <IP>: <NUM>: No more user authentication methods available. [preauth]
  [b5a9d6d9]          10x   0.5%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Did not receive identification string from <IP>
  [4c42e171]           8x   0.4%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: PAM <NUM> more authentication <*> logname= uid=<NUM> euid=<NUM> tty=ssh ruser= rhost=<IP>
  [19289348]           7x   0.3%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: PAM service(sshd) ignoring max retries; <NUM> > <NUM>
  [a56424f2]           7x   0.3%  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Received disconnect from <IP>: <NUM>: Closed due to user request. [preauth]
  [5224f7b6]           3x   0.1%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Disconnecting: Too many authentication failures for <*> [preauth]
  [f8f2dd58]           2x   0.1%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: message repeated <NUM> times: [ Failed password for root from <IP> port <NUM> <ID>]
  [3c90b4f6]           2x   0.1%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: PAM <NUM> more authentication failures; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= <*> user=root
  [c0a8efd0]           2x   0.1%  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: error: Received disconnect from <IP>: <NUM>: com.jcraft.jsch.JSchException: Auth fail [preauth]

Rare (possible anomalies):
  [84128150]           1x  first at line 1,869  !! Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: fatal: Write failed: Connection reset by peer [preauth]
      e.g. Dec 10 11:03:53 LabSZ sshd[25457]: fatal: Write failed: Connection reset by peer [preauth]
  [b8ac4d22]           1x  first at line 957  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:session): session opened for user fztu by (uid=<NUM>)
      e.g. Dec 10 09:32:20 LabSZ sshd[24680]: pam_unix(sshd:session): session opened for user fztu by (uid=0)
  [da988132]           1x  first at line 965  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:session): session closed for user fztu
      e.g. Dec 10 09:45:06 LabSZ sshd[24680]: pam_unix(sshd:session): session closed for user fztu

Drill down: logscan show OpenSSH_2k.log <id>
```

Now the log tells a story:

- Someone is guessing passwords. There are hundreds of failures, for `root` and for users that don't exist.
- One session was **opened** for the user `fztu`, at line 957, and closed at line 965. In a log full of failed logins, that is the line to check.

## 3. Look at the rare line

Use the same `--similarity` with `show`, because the ids depend on it:

```console
$ logscan show OpenSSH_2k.log b8ac4d22 --similarity 0.7
[b8ac4d22] 1x  Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:session): session opened for user fztu by (uid=<NUM>)
first seen at line 957

  Dec 10 09:32:20 LabSZ sshd[24680]: pam_unix(sshd:session): session opened for user fztu by (uid=0)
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

## 4. Know what a summary can hide

The `Accepted password` line was not in the summary. It has the same shape as the failures, so it was counted in this pattern:

```text
[a395b13b]  384x  <*> password for <*> from <IP> port <NUM> <ID>
```

That is 383 lines with `Failed` and one with `Accepted`. A `<*>` where you expect a fixed word means that different lines were merged. There are two ways to separate them.

**Remove the prefix that every line shares.** This works best, because only the message is compared. Here `sed` cuts the date, host and process:

```console
$ sed -E 's/^.{16}LabSZ sshd\[[0-9]+\]: //' OpenSSH_2k.log | logscan summarize - | sed -n '/Rare/,/^$/p'
Rare (possible anomalies):
  [cdbd914c]           1x  first at line 1,869  !! fatal: Write failed: Connection reset by peer [preauth]
      e.g. fatal: Write failed: Connection reset by peer [preauth]
  [b409560f]           1x  first at line 956  Accepted password for fztu from <IP> port <NUM> <ID>
      e.g. Accepted password for fztu from 119.137.62.142 port 49116 ssh2
  [d0043532]           1x  first at line 957  pam_unix(sshd:session): session opened for user fztu by (uid=<NUM>)
      e.g. pam_unix(sshd:session): session opened for user fztu by (uid=0)
  [193addaa]           1x  first at line 965  pam_unix(sshd:session): session closed for user fztu
      e.g. pam_unix(sshd:session): session closed for user fztu
```

The accepted login now has its own entry, even with the default similarity.

**Or use `--similarity 1.0`**, which merges only lines that are identical once numbers and ids are replaced. Nothing else is merged, but this log then has 186 patterns instead of 21, and you need about `--max-tokens 10000` to see them all.

If you already know the word that matters, `grep Accepted` is still the quickest check.

## The steps, for any log

1. Run `logscan summarize` and read the **Rare** section first.
2. If patterns are full of `<*>`, raise `--similarity` to 0.7 or remove the shared prefix.
3. Use `logscan show` to get the real lines and the line number of the first one.
4. Use `sed -n` or `grep` to read what happened around them.

*Log sample: Jieming Zhu, Shilin He, Pinjia He, Jinyang Liu, Michael R. Lyu. [Loghub: A Large Collection of System Log Datasets for AI-driven Log Analytics](https://arxiv.org/abs/2008.06448). ISSRE, 2023.*
