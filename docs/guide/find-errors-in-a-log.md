---
title: How to find errors in a log file, with a real example
order: 3
description: "How to find errors in a log file when you don't know what to search for: a walkthrough on a real SSH server log, and what a summary can hide."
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
2,000 lines -> 26 patterns (showing 26, ~1708 tokens)

Most frequent:
  [31bf8e40]         413x  20.6%  <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Received disconnect from <IP>: <NUM>: Bye Bye [preauth]
  [ad67d9e3]         384x  19.2%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:auth): authentication failure; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= <*> <*>
  [50ddc7f6]         383x  19.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed password for <*> from <IP> port <NUM> <ID>
  [19d0fca0]         135x   6.8%  <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:auth): check pass; user unknown
  [7c36c279]         135x   6.8%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed password for invalid user <*> from <IP> port <NUM> <ID>
  [61c7b213]         113x   5.7%  <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Invalid user <*> from <IP>
  [34fae079]         113x   5.7%  <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: input_userauth_request: invalid user <*> [preauth]
  [23095092]         110x   5.5%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: pam_unix(sshd:auth): authentication failure; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= <*>
  [9fa4e456]          85x   4.2%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: reverse mapping checking getaddrinfo for <*> [<IP>] failed - POSSIBLE BREAK-IN ATTEMPT!
  [bf780128]          45x   2.2%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: error: Received disconnect from <IP>: <NUM>: No more user authentication methods available. [preauth]
  [9ecc6d20]          34x   1.7%  <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Connection closed by <IP> [preauth]
  [e72fd266]          10x   0.5%  <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Did not receive identification string from <IP>
  [71d3e949]           7x   0.3%  <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: PAM service(sshd) ignoring max retries; <NUM> > <NUM>
  [838a516a]           7x   0.3%  <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Received disconnect from <IP>: <NUM>: Closed due to user request. [preauth]
  [2bd84091]           6x   0.3%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: PAM <NUM> more authentication failures; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= rhost=<IP>
  [c0229f62]           4x   0.2%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed none for invalid user <*> from <IP> port <NUM> <ID>
  [d3b6cc12]           3x   0.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Disconnecting: Too many authentication failures for <*> [preauth]
  [367e954c]           2x   0.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: message repeated <NUM> times: [ Failed password for root from <IP> port <NUM> <ID>]
  [ce18c098]           2x   0.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: PAM <NUM> more authentication failures; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= <*> user=root
  [8c5d65c2]           2x   0.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: error: Received disconnect from <IP>: <NUM>: com.jcraft.jsch.JSchException: Auth fail [preauth]
  [6f5f089c]           2x   0.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: PAM <NUM> more authentication failure; logname= uid=<NUM> euid=<NUM> tty=ssh ruser= rhost=<IP>

Rare (possible anomalies):
  [30c77439]           1x  first at line 1,869  !! Dec 10 11:03:53 LabSZ sshd[25457]: fatal: Write failed: Connection reset by peer [preauth]
  [53fd17d4]           1x  first at line 964  Dec 10 09:45:06 LabSZ sshd[24761]: Received disconnect from 119.137.62.142: 11: disconnected by user
  [8aa386c2]           1x  first at line 956  Dec 10 09:32:20 LabSZ sshd[24680]: Accepted password for fztu from 119.137.62.142 port 49116 ssh2
  [549387e7]           1x  first at line 957  Dec 10 09:32:20 LabSZ sshd[24680]: pam_unix(sshd:session): session opened for user fztu by (uid=0)
  [ecf44a18]           1x  first at line 965  Dec 10 09:45:06 LabSZ sshd[24680]: pam_unix(sshd:session): session closed for user fztu

Drill down: logscan show OpenSSH_2k.log <id>
```

Each pattern starts with `<MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]:`. That is the date, server and process that every line begins with. logscan finds such a shared prefix by itself and ignores it when it compares lines. The message is the part after it.

The summary already tells a story:

- Someone is guessing passwords. There are hundreds of failures, for `root` and for users that don't exist.
- The rare section has one **accepted** password, for the user `fztu`, at line 956. In a log full of failed logins, that is the line to check.

## 2. Look at the rare line

Copy its id to see the original line:

```console
$ logscan show OpenSSH_2k.log 8aa386c2
[8aa386c2] 1x  <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Accepted password for fztu from <IP> port <NUM> <ID>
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

A `<*>` in a pattern stands for words that vary. That keeps the summary short, but it also hides those words. This is the third pattern of the summary, without its prefix:

```text
[50ddc7f6]  383x  Failed password for <*> from <IP> port <NUM> <ID>
```

Which accounts did the attackers try? To see them apart, raise `--similarity`. It sets how alike two lines must be, and the default is 0.5:

```console
$ logscan summarize OpenSSH_2k.log --similarity 0.9 --max-tokens 8000 | grep 'Failed password for [a-z]* from'
  [e134e312]         368x  18.4%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed password for root from <IP> port <NUM> <ID>
  [0cc4f52a]           5x   0.2%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed password for uucp from <IP> port <NUM> <ID>
  [842797cb]           3x   0.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed password for ftp from <IP> port <NUM> <ID>
  [f88aaf6d]           3x   0.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed password for git from <IP> port <NUM> <ID>
  [367e954c]           2x   0.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: message repeated <NUM> times: [ Failed password for root from <IP> port <NUM> <ID>]
  [e1d09823]           2x   0.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed password for sshd from <IP> port <NUM> <ID>
  [79428aa8]           2x   0.1%  !! <MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]: Failed password for mysql from <IP> port <NUM> <ID>
```

Almost all attempts were for `root`. The summary has 129 patterns now instead of 26, so it also needs a larger `--max-tokens`. Use a high value only for a question like this one.

Use the same `--similarity` with `show` afterwards, because the patterns and their ids depend on it.

If you already know the word that matters, `grep Accepted` is still the quickest check.

## The steps, for any log

1. Run `logscan summarize` and read the **Rare** section first.
2. Use `logscan show` to get the real lines and the line number of the first one.
3. Use `sed -n` or `grep` to read what happened around them.
4. If an important pattern has a `<*>` where you need to know the words, run it again with a higher `--similarity`, such as 0.9.

*Log sample: Jieming Zhu, Shilin He, Pinjia He, Jinyang Liu, Michael R. Lyu. [Loghub: A Large Collection of System Log Datasets for AI-driven Log Analytics](https://arxiv.org/abs/2008.06448). ISSRE, 2023.*
