# Historical sales and credit dialogue scenarios

The two Gherkin files below preserve the complete scenarios from commit `f36885c`. They are historical inputs for review. The previous Python steps constructed their own database rows and fabricated replies. Those checks could pass regardless of production behavior. No live model or provider evaluation was performed.

## Where the behavior is checked now

| Historical intent | Current check | Scope and remaining work |
| --- | --- | --- |
| Save users and messages, restart a session with `/start`, retrieve history | [History tests](../../src/history.rs), especially `test_migration_legacy_context_and_redelivery` | Disposable MySQL migration, repeated writes, reset, isolation and preservation of ambiguous old rows. Run ignored database tests explicitly against a test instance. |
| Include prior replies in the right order and avoid duplicate current input | [Context tests](../../src/history.rs), especially `test_context_keeps_newest_complete_turns_and_one_current_input` | Verifies the actual prompt builder and budget. Prior third-party messages may arrive consecutively, so strict role alternation is an unreliable oracle. |
| Avoid duplicate processing and recover after storage and delivery failures | [Bot API tests](../../src/bot_api.rs) and [queue tests](../../crates/telegram-queue/src/tests.rs) | Exercise duplicate and edited updates, failed persistence, recovery, prepared replies, receipts and ambiguous sends. The old hard-coded apology and unconditional reconnect success do not establish recovery. |
| Price ranges, funnel stages, request for contact details and credit objections | [Sales](../../features/sales_bot.feature) and [credit](../../features/credit_expert_bot.feature) scenarios | Check the prompt files compiled into the bots. Verify the actual response separately in a model evaluation. |
| Engagement and phone sharing | [Sales analytics scenarios](../../features/sales_bot.feature) | Exercise the native Python analytics API. The Bot API handlers have separate persistence and transport boundaries. |
| Greeting, qualification dialogue, product recommendations, shipping, objections and follow-up | Historical cases below | Review model outputs separately using authorized provider fixtures, current facts, a specified model and the prompt version. |

## Using the scenarios for future evaluations

Use synthetic user identities. Record the model, prompt variant, prior turns and available product information. Compare the output to the supported task and note missing context, unsupported claims and irrelevant follow-ups. The quoted phrases are historical examples. Verify price, warranty, financing, stock, delivery, health and financial claims independently before treating any expected answer as correct. An answer that acknowledges missing information can be appropriate when inventory or terms are unavailable.

## Original sales scenarios

```gherkin
# language: en

Feature: Sales Bot — AI consultant for massage chairs
  As a sales manager
  I want to use an AI bot to consult customers
  So that I can increase massage chair sales

  Background:
    Given the MySQL database is configured
    And the OpenAI client is initialized

  # ========== User management ==========

  Scenario: Saving a new user
    Given a user with id 123456 and name "sample_client"
    When the bot saves the user to the database
    Then the user exists in table "bot_users"
    And the user name is "sample_client"

  Scenario: Updating an existing user
    Given a user with id 123456 already exists in the database
    And the user changed username to "sample_handle"
    When the bot saves the user to the database
    Then the user username is updated to "sample_handle"

  # ========== Message handling ==========

  Scenario: Saving an incoming message
    Given a user with id 123456 sent the message "Hello!"
    When the bot saves the message to the database
    Then the message is saved with direction "incoming"
    And the message text is "Hello!"

  Scenario: Saving an outgoing message
    Given the bot sends a reply to user 123456
    When the bot saves an outgoing message "Hi!"
    Then the message is saved with direction "outgoing"

  # ========== Session handling ==========

  Scenario: Creating a new session on /start
    Given a user with id 123456 sent /start
    When the bot creates a new session
    Then the session is created with state "greeting"
    And the session is active

  Scenario: Ending the previous session on a new /start
    Given user 123456 has an active session
    When the user sends /start again
    Then the previous session is deactivated
    And a new active session is created

  # ========== Conversation history ==========

  Scenario: Getting conversation history
    Given user 123456 sent 5 messages
    And the bot replied to each
    When conversation history is requested with limit 20
    Then 10 messages are returned
    And messages are sorted by time

  Scenario: History limit
    Given user 123456 has 50 messages in history
    When conversation history is requested with limit 10
    Then only the last 10 messages are returned

  # ========== Greeting ==========

  Scenario: /start sends a greeting
    Given a new user "sample_client" sent /start
    When the bot handles the command
    Then the bot sends a greeting with name "sample_client"
    And the bot asks clarifying questions
    And the bot recommends the GenericBrand Premium lineup

  # ========== AI responses ==========

  Scenario: Generating an AI response to a pricing question
    Given the user asks "How much does a massage chair cost?"
    When the bot generates an AI response
    Then the response contains product lineup information
    And the response is a reasonable length

  Scenario: AI uses the system prompt
    When AI messages are built
    Then the first message has role "system"
    And the system prompt contains "GenericBrand"

  Scenario: Conversation history is passed to AI
    Given the history contains 3 user messages
    And 3 bot replies
    When AI messages are built
    Then messages include the conversation history
    And roles alternate between "user" and "assistant"

  # ========== Error handling ==========

  Scenario: AI error returns a fallback message
    Given the OpenAI API is unavailable
    When the bot tries to generate a response
    Then the bot returns an error message
    And the message contains "Sorry"

  Scenario: Reconnecting to MySQL after connection loss
    Given the MySQL connection is lost
    When the bot tries to save a message
    Then the bot reconnects to the database
    And the message is saved successfully

  # ========== Product lineup ==========

  Scenario: R5 model information
    When the customer asks about the budget model
    Then the bot recommends GenericBrand Premium R5
    And it indicates a price up to 120k

  Scenario: R7 model information
    When the customer asks about the mid-range segment
    Then the bot recommends GenericBrand Premium R7
    And it indicates a price up to 200k
    And it mentions 4D massage and zero gravity

  Scenario: R9 model information
    When the customer asks about the top model
    Then the bot recommends GenericBrand Premium R9
    And it indicates a price up to 300k
    And it mentions all premium features

  # ========== Sales stages ==========

  Scenario Outline: Sales funnel stages
    Given the customer is at stage "<stage>"
    When the bot replies to the customer
    Then the bot follows the strategy for stage "<stage>"

    Examples:
      | stage                 |
      | needs discovery       |
      | detail clarification  |
      | model presentation    |
      | objection handling    |
      | closing               |

  # ========== Purchase scenarios: typical customers ==========

  Scenario: Buying for yourself — office worker with back pain
    Given the customer "sample_client" works in an office 8+ hours a day
    And they have lower back and neck pain
    And the budget is up to 200 thousand rubles
    When the customer describes their problem
    Then the bot identifies a need for therapeutic massage
    And it recommends model R7 with a heating function
    And it highlights programs for back and neck

  Scenario: Buying as a gift for parents
    Given the customer "sample_client" is looking for a gift for parents
    And the parents are 60+ years old
    And easy controls are important
    When the customer clarifies requirements
    Then the bot asks about the parents' health
    And it recommends a model with a simple remote
    And it mentions gift wrapping

  Scenario: Buying for a country house — premium customer
    Given the customer "Dmitry" is setting up a spa zone in a cottage
    And the budget is unlimited
    And a premium look is important
    When the customer asks for top options
    Then the bot presents the flagship model R9
    And it describes all premium features
    And it offers upholstery color options

  Scenario: Buying for a family — universal use
    Given the customer "Elena" is choosing a chair for the whole family
    And family height range is from 155 to 190 cm
    And the chair will be used by 4 people
    When the customer describes the situation
    Then the bot asks about height and weight range
    And it recommends a model with automatic height adjustment
    And it mentions user profile settings

  Scenario: Amateur athlete — recovery after workouts
    Given the customer "Igor" trains 4 times a week
    And muscle recovery is needed
    And deep massage is desired
    When the customer asks about a suitable model
    Then the bot recommends a model with intense 4D massage
    And it mentions a program for athletes
    And it describes the stretching function

  # ========== Objection handling scenarios ==========

  Scenario: Objection "Too expensive"
    Given the customer is interested in model R7
    But they say the price 200 thousand is too high
    When the bot handles the price objection
    Then the bot offers an installment plan with no overpayment
    And it compares the cost to massage therapist visits
    And it mentions a 3-year warranty

  Scenario: Objection "I need to think"
    Given the customer has received all info about the model
    But they say they need to think
    When the bot handles the objection
    Then the bot asks what concerns the customer
    And it offers a showroom test drive
    And it mentions a limited-time promotion

  Scenario: Objection "Competitors are cheaper"
    Given the customer compares with Chinese alternatives
    And they mention a price 2x lower
    When the bot responds to competitor comparison
    Then the bot explains the difference in mechanism quality
    And it mentions local warranty service in Russia
    And it suggests checking customer reviews

  Scenario: Objection "It takes too much space"
    Given the customer lives in a 45 sq.m apartment
    And they worry about the chair size
    When the bot responds to the size objection
    Then the bot provides the exact dimensions
    And it mentions a folding feature
    And it offers help with measurements

  Scenario: Objection "Not sure I'll use it"
    Given the customer doubts regular use
    And they worry the chair will gather dust
    When the bot works with this objection
    Then the bot provides usage statistics
    And it mentions in-app reminders
    And it offers a trial period

  # ========== Deal closing scenarios ==========

  Scenario: Successful closing with delivery to Moscow
    Given the customer chose model R7 in black
    And they are ready to buy
    And they are in Moscow
    When the bot closes the deal
    Then the bot asks for the delivery address
    And it offers free delivery and assembly
    And it asks for a convenient time

  Scenario: Closing with delivery to a region
    Given a customer from Novosibirsk chose a model
    And they are ready to place an order
    When the bot processes a regional order
    Then the bot calculates delivery cost
    And it provides delivery time estimates
    And it offers cargo insurance

  Scenario: Installment plan
    Given the customer wants model R9 for 280 thousand
    And they request an installment plan for 12 months
    When the bot processes an installment plan
    Then the bot calculates the monthly payment
    And it explains the no-overpayment terms
    And it requests application details

  Scenario: Corporate sale to an office
    Given the customer represents a company
    And they want to buy 3 chairs for a break room
    When the bot processes a B2B request
    Then the bot offers a corporate discount
    And it asks for billing details for the invoice
    And it offers an extended warranty

  # ========== Special cases ==========

  Scenario: Customer with special needs
    Given the customer buys a chair for someone with arthritis
    And a gentle massage is needed
    When the bot consults on special needs
    Then the bot recommends a model with adjustable intensity
    And it mentions air compression massage
    And it advises consulting a doctor

  Scenario: Returning customer after a long pause
    Given the customer talked 2 weeks ago
    And they returned with a decision to buy
    When the bot recognizes a returning customer
    Then the bot greets by name
    And it recalls the previously chosen model
    And it checks current promotions

  Scenario: Customer wants to compare all models
    Given the customer asks for a comparison table
    And the budget is not decided
    When the bot builds a comparison
    Then the bot sends a brief summary of models
    And it highlights key differences
    And it offers help choosing

  Scenario: Negative review of a previous experience
    Given the customer complains about a bad experience with another brand
    And they are skeptical
    When the bot handles a skeptic
    Then the bot expresses understanding
    And it explains GenericBrand differences
    And it offers a showroom demo

  # ========== Night and weekend scenarios ==========

  Scenario: Message outside working hours
    Given the customer writes at 3am
    When the bot replies to a late-night message
    Then the bot consults as usual
    And it warns about callback time
    And it offers to leave contact for a manager

  Scenario: Urgent order before a holiday
    Given there are 5 days left until New Year
    And the customer wants to receive the chair as a gift in time
    When the bot handles an urgent order
    Then the bot checks stock availability
    And it offers express delivery
    And it states the order deadline
```

## Original credit scenarios

```gherkin
Feature: Credit Expert Bot Logic
  As a user with debt issues
  I want to get advice from a credit expert
  So that I can solve my financial problems

  Background:
    Given the database is initialized
    And the AI service is mocked

  Scenario: Initial greeting
    When the user sends "/start"
    Then the bot should save the user
    And the bot should create a new session
    And the bot should reply with "Здравствуйте! Я кредитный эксперт. Вижу, что обратились по вопросу долгов. Помогу разобраться. Как к вам обращаться?"

  Scenario: Qualification flow - User provides name
    Given a user "User123" exists
    And the user has started a conversation
    When the user sends "Меня зовут клиент"
    Then the bot should reply with text containing "Клиент, подскажите, вы уже решили заниматься вопросом с долгами или пока изучаете варианты?"

  Scenario: Qualification flow - User is studying options
    Given a user "User123" exists
    And the conversation history contains:
      | role      | content |
      | assistant | Клиент, подскажите, вы уже решили заниматься вопросом с долгами или пока изучаете варианты? |
    When the user sends "Пока изучаю"
    Then the bot should reply with text containing "Какая ситуация с долгами?"

  Scenario: Transition to call
    Given a user "User123" exists
    And the conversation history contains:
      | role      | content |
      | user      | Долг 800 тысяч, просрочки есть |
      | assistant | Понимаю, тяжело. Коллекторы звонят? |
    When the user sends "Да, звонят"
    Then the bot should reply with text containing "предлагаю созвониться"
    And the bot should reply with text containing "10-15 минут"

  Scenario: Objection - How much does it cost
    Given a user "User123" exists
    When the user sends "Сколько стоит?"
    Then the bot should reply with text containing "Стоимость зависит от вашей ситуации"
    And the bot should reply with text containing "Консультация бесплатная"

  Scenario: Objection - I need to think
    Given a user "User123" exists
    When the user sends "Мне нужно подумать"
    Then the bot should reply with text containing "пока думаете — долг растет"
    And the bot should reply with text containing "Давайте просто созвонимся"

  Scenario: Objection - Can we do this in chat
    Given a user "User123" exists
    When the user sends "Можно в переписке?"
    Then the bot should reply with text containing "за 10 минут разговора разберем то, на что в переписке уйдет час"
```
