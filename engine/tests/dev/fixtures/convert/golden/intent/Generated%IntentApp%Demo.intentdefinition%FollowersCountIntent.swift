//
// FollowersCountIntent.swift
//
// This file was automatically generated and should not be edited.
//

#if canImport(Intents)

import Intents

@available(iOS 12.0, macOS 11.0, watchOS 5.0, *) @available(tvOS, unavailable)
@objc(FollowersCountIntent)
public class FollowersCountIntent: INIntent {

    @NSManaged public var account: String?
    @NSManaged public var accounts: [Account]?

}

/*!
 @abstract Protocol to declare support for handling a FollowersCountIntent. By implementing this protocol, a class can provide logic for resolving, confirming and handling the intent.
 @discussion The minimum requirement for an implementing class is that it should be able to handle the intent. The confirmation method is optional. The handling method is always called last, after confirming the intent.
 */
@available(iOS 12.0, macOS 11.0, watchOS 5.0, *) @available(tvOS, unavailable)
@objc(FollowersCountIntentHandling)
public protocol FollowersCountIntentHandling: NSObjectProtocol {

    /*!
     @abstract Dynamic options methods - provide options for the parameter at runtime
     @discussion Called to query dynamic options for the parameter and this intent in its current form.

     @param  intent The input intent
     @param  searchTerm The search term
     @param  completion The response block contains options for the parameter
     */
    @available(iOS 14.0, macOS 11.0, watchOS 7.0, *)
    @available(*, renamed: "provideAccountOptionsCollection(for:searchTerm:)")
    @objc(provideAccountOptionsCollectionForFollowersCount:searchTerm:withCompletion:)
    func provideAccountOptionsCollection(for intent: FollowersCountIntent, searchTerm: String?, with completion: @escaping (INObjectCollection<NSString>?, Error?) -> Swift.Void)

    @available(iOS 14.0, macOS 11.0, watchOS 7.0, *)
    @objc(provideAccountOptionsCollectionForFollowersCount:searchTerm:withCompletion:)
    func provideAccountOptionsCollection(for intent: FollowersCountIntent, searchTerm: String?) async throws -> INObjectCollection<NSString>

    @available(iOS 14.0, macOS 11.0, watchOS 7.0, *)
    @available(*, renamed: "provideAccountsOptionsCollection(for:)")
    @objc(provideAccountsOptionsCollectionForFollowersCount:withCompletion:)
    func provideAccountsOptionsCollection(for intent: FollowersCountIntent, with completion: @escaping (INObjectCollection<Account>?, Error?) -> Swift.Void)

    @available(iOS 14.0, macOS 11.0, watchOS 7.0, *)
    @objc(provideAccountsOptionsCollectionForFollowersCount:withCompletion:)
    func provideAccountsOptionsCollection(for intent: FollowersCountIntent) async throws -> INObjectCollection<Account>

    @available(*, renamed: "confirm(intent:)")
    @objc(confirmFollowersCount:completion:)
    optional func confirm(intent: FollowersCountIntent, completion: @escaping (FollowersCountIntentResponse) -> Swift.Void)

    /*!
     @abstract Confirmation method - Validate that this intent is ready for the next step (i.e. handling)
     @discussion Called prior to asking the app to handle the intent. The app should return a response object that contains additional information about the intent, which may be relevant for the system to show the user prior to handling. If unimplemented, the system will assume the intent is valid, and will assume there is no additional information relevant to this intent.

     @param  intent The input intent
     @param  completion The response block contains a FollowersCountIntentResponse containing additional details about the intent that may be relevant for the system to show the user prior to handling.

     @see FollowersCountIntentResponse
     */
    @available(iOS 13.0, macOS 11.0, watchOS 6.0, *)
    @objc(confirmFollowersCount:completion:)
    optional func confirm(intent: FollowersCountIntent) async -> FollowersCountIntentResponse

    /*!
     @abstract Handling method - Execute the task represented by the FollowersCountIntent that's passed in
     @discussion Called to actually execute the intent. The app must return a response for this intent.

     @param  intent The input intent
     @param  completion The response handling block takes a FollowersCountIntentResponse containing the details of the result of having executed the intent

     @see  FollowersCountIntentResponse
     */
    @available(*, renamed: "handle(intent:)")
    @objc(handleFollowersCount:completion:)
    optional func handle(intent: FollowersCountIntent, completion: @escaping (FollowersCountIntentResponse) -> Swift.Void)
    
    @available(iOS 13.0, macOS 11.0, watchOS 6.0, *)
    @objc(handleFollowersCount:completion:)
    optional func handle(intent: FollowersCountIntent) async -> FollowersCountIntentResponse

    /*!
     @abstract Default values for parameters with dynamic options
     @discussion Called to query the parameter default value.
     */
    @available(iOS 14.0, macOS 11.0, watchOS 7.0, *)
    @objc(defaultAccountForFollowersCount:)
    optional func defaultAccount(for intent: FollowersCountIntent) -> String?

    @available(iOS 14.0, macOS 11.0, watchOS 7.0, *)
    @objc(defaultAccountsForFollowersCount:)
    optional func defaultAccounts(for intent: FollowersCountIntent) -> [Account]?

    /*!
     @abstract Deprecated dynamic options methods.
     */
    @available(iOS, introduced: 13.0, deprecated: 14.0, message: "")
    @available(watchOS, introduced: 6.0, deprecated: 7.0, message: "")
    @objc(provideAccountOptionsForFollowersCount:withCompletion:)
    optional func provideAccountOptions(for intent: FollowersCountIntent, with completion: @escaping ([String]?, Error?) -> Swift.Void)

    @available(iOS, introduced: 13.0, deprecated: 14.0, message: "")
    @available(watchOS, introduced: 6.0, deprecated: 7.0, message: "")
    @objc(provideAccountsOptionsForFollowersCount:withCompletion:)
    optional func provideAccountsOptions(for intent: FollowersCountIntent, with completion: @escaping ([Account]?, Error?) -> Swift.Void)

}

/*!
 @abstract Constants indicating the state of the response.
 */
@available(iOS 12.0, macOS 11.0, watchOS 5.0, *) @available(tvOS, unavailable)
@objc public enum FollowersCountIntentResponseCode: Int {
    case unspecified = 0
    case ready
    case continueInApp
    case inProgress
    case success
    case failure
    case failureRequiringAppLaunch
}

@available(iOS 12.0, macOS 11.0, watchOS 5.0, *) @available(tvOS, unavailable)
@objc(FollowersCountIntentResponse)
public class FollowersCountIntentResponse: INIntentResponse {

    /*!
     @abstract The response code indicating your success or failure in confirming or handling the intent.
     */
    @objc public fileprivate(set) var code: FollowersCountIntentResponseCode = .unspecified

    /*!
     @abstract Initializes the response object with the specified code and user activity object.
     @discussion The app extension has the option of capturing its private state as an NSUserActivity and returning it as the 'currentActivity'. If the app is launched, an NSUserActivity will be passed in with the private state. The NSUserActivity may also be used to query the app's UI extension (if provided) for a view controller representing the current intent handling state. In the case of app launch, the NSUserActivity will have its activityType set to the name of the intent. This intent object will also be available in the NSUserActivity.interaction property.

     @param  code The response code indicating your success or failure in confirming or handling the intent.
     @param  userActivity The user activity object to use when launching your app. Provide an object if you want to add information that is specific to your app. If you specify nil, the system automatically creates a user activity object for you, sets its type to the class name of the intent being handled, and fills it with an INInteraction object containing the intent and your response.
     */
    @objc(initWithCode:userActivity:)
    public convenience init(code: FollowersCountIntentResponseCode, userActivity: NSUserActivity?) {
        self.init()
        self.code = code
        self.userActivity = userActivity
    }

}

#endif
