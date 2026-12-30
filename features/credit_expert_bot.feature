Feature: Credit expert bot

  Scenario: Missing credentials fail before connecting to external services
    When I start the credit expert bot without a token
    Then startup rejects "CREDIT_EXPERT_BOT_TOKEN"

  Scenario Outline: The shipped prompt guides the consultation
    When I read the credit expert system prompt
    Then it includes the credit guidance "<guidance>"

    Examples:
      | guidance                                      |
      | Как могу к вам обращаться?                    |
      | какой примерно долг и есть ли просрочки?      |
      | Коллекторы уже звонят?                        |
      | предлагаю созвониться на 10 минут             |
      | Консультация бесплатная                       |
      | Отвечу, когда решите                          |
      | 10 минут разговора заменят час переписки      |
