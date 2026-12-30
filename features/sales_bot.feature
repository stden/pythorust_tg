Feature: Sales bot and conversion analytics

  Scenario: Missing credentials fail before connecting to external services
    When I start the sales bot without a token
    Then startup rejects "SALES_BOT_TOKEN"

  Scenario Outline: Model prices and features in the shipped control prompt
    When I load the control prompt
    Then the row for "<model>" contains "<price>" and "<feature>"

    Examples:
      | model | price      | feature            |
      | R5    | до 120 тыс | базовый 3D-массаж  |
      | R7    | до 200 тыс | нулевая гравитация |
      | R9    | до 300 тыс | растяжка           |

  Scenario Outline: Sales funnel stages
    When I load the control prompt
    Then the sales instructions contain "<stage>"

    Examples:
      | stage                    |
      | Выявление потребностей   |
      | Уточнение деталей        |
      | Презентация              |
      | Работа с возражениями    |
      | Закрытие сделки          |

  Scenario: Ignore commands and bot replies for engagement
    Given a new sales analytics session
    When the following messages are recorded
      | direction | text     |
      | incoming  | /start   |
      | outgoing  | Hello!   |
    Then there are 2 messages and 0 customer turns

  Scenario: Count multiple replies and phone sharing
    Given a new sales analytics session
    When the following messages are recorded
      | direction | text             |
      | incoming  | Хочу купить R5   |
      | outgoing  | Ваш телефон?     |
      | incoming  | +49 123 456 7890 |
    Then there are 3 messages and 2 customer turns
    And the session records a phone number

  Scenario Outline: Distinguish sales intent from product questions
    When I classify the sales message "<message>"
    Then the conversion reason is "<reason>"

    Examples:
      | message                | reason           |
      | Хочу купить R5         | purchase_intent  |
      | Беру R7                | purchase_intent  |
      | Оформляем R9           | purchase_intent  |
      | Доставка, давай завтра | checkout_details |
      | +49 123 456 7890       | phone_shared     |
      | Сколько стоит?         | none             |
      | Мне нужно подумать     | none             |
      | Слишком дорого         | none             |
      | Скидки для семьи?      | none             |
      | Есть рассрочка?        | none             |
      | Что выбрать в подарок? | none             |
