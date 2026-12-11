---
title: Your first ticket
group: start
order: 3
description: Give the director a small change, agree on how to check it and follow it through the dashboard.
---

# Your first ticket

With the dashboard open, press `Tab` from **Builds** to focus **#general**. This is where you talk to the director.

## Describe a small change

Pick something you can check in a minute. Tell the director what should happen, how to tell it worked and what to leave alone.

> Draft a ticket to add a Testing section to our README. Use the command our CI job runs and check it in a fresh checkout. Leave CI and the tests unchanged. Show me the ticket before starting.

Press `Enter` to send. The director can ask follow-up questions and turn your request into a ticket.

**Already working with another coding agent?** Any agent that can run the Autobuild CLI in your repository can file tickets too. Try asking it to “File what we just discussed as a ready ticket in Autobuild.”

## Give the go-ahead

**Ready means permission to start.** If your agent filed the ticket as ready, the director can pick it up right away.

If you asked the director for a draft, review it and reply in **#general**.

> T-1 looks good. Mark it ready and start the build.

The director can pick up other ready tickets too. By default, approved changes can merge into your local base branch.

## Follow the work

Select the ticket in **Builds** and press `Enter` to open its channel. Press `Esc` to return to the tabs. Check **#general** for questions.

Finished builds leave the active list. Ask the director what landed, then try the command in the updated README.

[Follow a running build →](operating.md)
